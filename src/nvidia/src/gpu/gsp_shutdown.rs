//! Retryable host-side gate for GSP shutdown and DMA retirement.
//!
//! This is nvdriver's prepare-reload policy, not a claim that stock RM stops at
//! every error. Stock 580.178.04 `kgspUnloadRm_IMPL` continues teardown after an
//! RPC error. A live sysfs caller needs stronger guarantees before PCI unbind:
//! preserve one submitted request across timeouts, then require suspend,
//! firmware stop and DMA retirement, in that order.

const ENODEV: i32 = -19;
const EREMOTEIO: i32 = -121;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Phase {
    #[default]
    Idle = 0,
    Reply = 1,
    Suspend = 2,
    Stop = 3,
    Retire = 4,
    Done = 5,
    Rejected = 6,
    TransportStopped = 7,
}

/// All-zero is valid; ownership remains with the caller across every error.
#[derive(Clone, Copy, Debug, Default)]
pub struct Shutdown {
    phase: Phase,
    sequence: u32,
    firmware_status: u32,
}

/// Operations act on the same retained firmware queues and DMA owner each time.
/// Every wait must be bounded. `wait_unload` must not discard a timed-out request.
pub trait ShutdownOps {
    fn firmware_running(&self) -> bool;
    fn send_unload(&mut self) -> Result<u32, i32>;
    fn wait_unload(&mut self, sequence: u32) -> Result<u32, i32>;
    fn wait_suspend(&mut self) -> Result<(), i32>;
    fn stop_firmware(&mut self) -> Result<(), i32>;
    fn retire_dma(&mut self) -> Result<(), i32>;
}

impl Shutdown {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn started(&self) -> bool {
        self.phase != Phase::Idle
    }

    pub fn firmware_status(&self) -> u32 {
        self.firmware_status
    }

    /// Continue at the first unconfirmed operation. A successful repeat is a
    /// no-op; a rejected RPC is latched rather than silently resubmitted.
    pub fn advance(&mut self, ops: &mut impl ShutdownOps) -> Result<(), i32> {
        if self.phase == Phase::Idle {
            if ops.firmware_running() {
                self.sequence = ops.send_unload()?;
                self.phase = Phase::Reply;
            } else {
                self.phase = Phase::Stop;
            }
        }
        if self.phase == Phase::Reply {
            if !ops.firmware_running() {
                self.phase = Phase::TransportStopped;
                return Err(ENODEV);
            }
            self.firmware_status = match ops.wait_unload(self.sequence) {
                Ok(status) => status,
                Err(error) => {
                    if !ops.firmware_running() {
                        self.phase = Phase::TransportStopped;
                    }
                    return Err(error);
                }
            };
            if self.firmware_status != 0 {
                self.phase = Phase::Rejected;
            } else {
                self.phase = Phase::Suspend;
            }
        }
        if self.phase == Phase::TransportStopped {
            return Err(ENODEV);
        }
        if self.phase == Phase::Rejected {
            return Err(EREMOTEIO);
        }
        if self.phase == Phase::Suspend {
            ops.wait_suspend()?;
            self.phase = Phase::Stop;
        }
        if self.phase == Phase::Stop {
            ops.stop_firmware()?;
            self.phase = Phase::Retire;
        }
        if self.phase == Phase::Retire {
            ops.retire_dma()?;
            self.phase = Phase::Done;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[derive(Default)]
    struct Firmware {
        running: bool,
        fail: Option<&'static str>,
        status: u32,
        stop_transport_on_reply: bool,
        calls: Vec<(&'static str, u32)>,
    }

    impl Firmware {
        fn live() -> Self {
            Self {
                running: true,
                ..Self::default()
            }
        }

        fn op(&mut self, name: &'static str, seq: u32) -> Result<(), i32> {
            self.calls.push((name, seq));
            if self.fail == Some(name) {
                self.fail = None;
                Err(-110)
            } else {
                Ok(())
            }
        }
    }

    impl ShutdownOps for Firmware {
        fn firmware_running(&self) -> bool {
            self.running
        }
        fn send_unload(&mut self) -> Result<u32, i32> {
            self.op("send", 37)?;
            Ok(37)
        }
        fn wait_unload(&mut self, seq: u32) -> Result<u32, i32> {
            self.op("reply", seq)?;
            if self.stop_transport_on_reply {
                self.running = false;
                return Err(ENODEV);
            }
            Ok(self.status)
        }
        fn wait_suspend(&mut self) -> Result<(), i32> {
            self.op("suspend", 0)
        }
        fn stop_firmware(&mut self) -> Result<(), i32> {
            self.op("stop", 0)
        }
        fn retire_dma(&mut self) -> Result<(), i32> {
            self.op("retire", 0)
        }
    }

    #[test]
    fn success_confirms_firmware_before_retirement_and_is_cached() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(
            f.calls,
            [
                ("send", 37),
                ("reply", 37),
                ("suspend", 0),
                ("stop", 0),
                ("retire", 0)
            ]
        );
        assert_eq!(s.phase(), Phase::Done);
        let before = f.calls.clone();
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(f.calls, before);
    }

    #[test]
    fn timeout_keeps_the_original_sequence_and_all_dma() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.fail = Some("reply");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(s.phase(), Phase::Reply);
        assert_eq!(f.calls, [("send", 37), ("reply", 37)]);
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(
            f.calls,
            [
                ("send", 37),
                ("reply", 37),
                ("reply", 37),
                ("suspend", 0),
                ("stop", 0),
                ("retire", 0)
            ]
        );
    }

    #[test]
    fn stopped_transport_latches_failure_and_retains_dma() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.stop_transport_on_reply = true;
        assert_eq!(s.advance(&mut f), Err(ENODEV));
        assert_eq!(s.phase(), Phase::TransportStopped);
        assert_eq!(s.advance(&mut f), Err(ENODEV));
        assert_eq!(f.calls, [("send", 37), ("reply", 37)]);
    }

    #[test]
    fn explicit_firmware_failure_is_latched_without_teardown() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.status = 0x40;
        assert_eq!(s.advance(&mut f), Err(EREMOTEIO));
        assert_eq!(s.firmware_status(), 0x40);
        assert_eq!(f.calls, [("send", 37), ("reply", 37)]);
        assert_eq!(s.phase(), Phase::Rejected);
        let before = f.calls.clone();
        assert_eq!(s.advance(&mut f), Err(EREMOTEIO));
        assert_eq!(f.calls, before);
        assert_eq!(s.phase(), Phase::Rejected);
    }

    #[test]
    fn delayed_suspend_retries_only_confirmation() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.fail = Some("suspend");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(s.phase(), Phase::Suspend);
        assert_eq!(f.calls.last(), Some(&("suspend", 0)));
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(f.calls.iter().filter(|(n, _)| *n == "send").count(), 1);
        assert_eq!(f.calls.iter().filter(|(n, _)| *n == "reply").count(), 1);
    }

    #[test]
    fn failed_firmware_stop_never_retires_dma() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.fail = Some("stop");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(s.phase(), Phase::Stop);
        assert!(!f.calls.iter().any(|(n, _)| *n == "retire"));
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(f.calls.iter().filter(|(n, _)| *n == "send").count(), 1);
    }

    #[test]
    fn failed_retirement_retries_without_another_firmware_stop() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.fail = Some("retire");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(s.phase(), Phase::Retire);
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(
            f.calls,
            [
                ("send", 37),
                ("reply", 37),
                ("suspend", 0),
                ("stop", 0),
                ("retire", 0),
                ("retire", 0)
            ]
        );
        assert_eq!(s.phase(), Phase::Done);
    }

    #[test]
    fn partial_boot_still_requires_a_confirmed_hardware_stop() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::default());
        f.fail = Some("stop");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(f.calls, [("stop", 0)]);
        assert_eq!(s.advance(&mut f), Ok(()));
        assert_eq!(f.calls, [("stop", 0), ("stop", 0), ("retire", 0)]);
    }

    #[test]
    fn unsubmitted_request_does_not_consume_a_reply() {
        let (mut s, mut f) = (Shutdown::default(), Firmware::live());
        f.fail = Some("send");
        assert_eq!(s.advance(&mut f), Err(-110));
        assert_eq!(s.phase(), Phase::Idle);
        assert_eq!(f.calls, [("send", 37)]);
        assert_eq!(s.advance(&mut f), Ok(()));
    }
}
