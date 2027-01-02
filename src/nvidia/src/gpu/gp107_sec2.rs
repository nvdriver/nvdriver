// SPDX-License-Identifier: MIT
//! GP107 SEC2 command transport after the signed ACR loader has started SEC2.
//! Register and queue formats follow Linux v6.8 Nouveau nvkm/engine/sec2/gp102.c,
//! nvkm/falcon/{cmdq,msgq,gp102}.c, and include/nvfw/sec2.h.
//!
//! This deliberately stays separate from `gp104_sec2.rs`: GP107 accepts a message cursor at the
//! one-past-end ring boundary (`contains_or_end`) and a 32-byte minimum ring, while the GP104
//! transport rejects both. Keeping the copies apart preserves each chip's observed policy; do not
//! merge them without deciding that difference.

use super::gp107_acr::{
    bootstrap_command, check_bootstrap_reply, BootstrapReplyError, GraphicsFalcon,
};
use super::gr_golden::is_pri_error;
use super::registers::RegisterIo;
use nv_rs_abi::NvStatus;

const EMEM_BASE: u32 = 0x100_0000;
pub const GP107_SEC2: u32 = 0x87000;
const CMD_HEAD: u32 = GP107_SEC2 + 0xa00;
const CMD_TAIL: u32 = GP107_SEC2 + 0xa04;
const MSG_HEAD: u32 = GP107_SEC2 + 0xa30;
const MSG_TAIL: u32 = GP107_SEC2 + 0xa34;
const EMEM_CONTROL: u32 = GP107_SEC2 + 0xac0;
const EMEM_DATA: u32 = GP107_SEC2 + 0xac4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io(NvStatus),
    Malformed,
    Timeout,
    Rejected(BootstrapReplyError),
}

impl From<NvStatus> for Error {
    fn from(status: NvStatus) -> Self {
        Self::Io(status)
    }
}

#[derive(Clone, Copy)]
struct Ring {
    start: u32,
    end: u32,
}

impl Ring {
    fn from_descriptor(entry: &[u8]) -> Result<Self, Error> {
        let start = u32::from_le_bytes(entry[..4].try_into().map_err(|_| Error::Malformed)?);
        let size = u32::from(u16::from_le_bytes([entry[4], entry[5]]));
        let end = start.checked_add(size).ok_or(Error::Malformed)?;
        if entry[6] != 0
            || start < EMEM_BASE
            || end > EMEM_BASE + 0x1_0000
            || size < 32
            || (start | size) & 3 != 0
        {
            return Err(Error::Malformed);
        }
        Ok(Self { start, end })
    }

    fn contains(self, position: u32) -> bool {
        position >= self.start && position < self.end && position & 3 == 0
    }

    /// A ring pointer may sit at the one-past-end boundary after an exact-fit reply.
    fn contains_or_end(self, position: u32) -> bool {
        position == self.end || self.contains(position)
    }
}

fn read_emem(io: &mut impl RegisterIo, address: u32, bytes: &mut [u8]) -> Result<(), Error> {
    io.write32(EMEM_CONTROL, (1 << 25) | (address - EMEM_BASE))?;
    for part in bytes.as_chunks_mut::<4>().0 {
        crate::le::idx::copy(part, &io.read32(EMEM_DATA)?.to_le_bytes());
    }
    Ok(())
}

fn write_emem(io: &mut impl RegisterIo, address: u32, bytes: &[u8]) -> Result<(), Error> {
    io.write32(EMEM_CONTROL, (1 << 24) | (address - EMEM_BASE))?;
    for part in bytes.as_chunks::<4>().0 {
        io.write32(EMEM_DATA, u32::from_le_bytes(*part))?;
    }
    Ok(())
}

struct Queues {
    command: Ring,
    message: Ring,
}

impl Queues {
    fn initialize(
        io: &mut impl RegisterIo,
        polls: usize,
        mut wait: impl FnMut(),
    ) -> Result<Self, Error> {
        for _ in 0..polls {
            let head = io.read32(MSG_HEAD)?;
            let tail = io.read32(MSG_TAIL)?;
            if is_pri_error(head) || is_pri_error(tail) {
                return Err(Error::Malformed);
            }
            if head == tail {
                wait();
                continue;
            }
            if tail < EMEM_BASE
                || tail & 3 != 0
                || head != tail.checked_add(32).ok_or(Error::Malformed)?
                || head > EMEM_BASE + 0x1_0000
            {
                return Err(Error::Malformed);
            }
            let mut init = [0u8; 32];
            read_emem(io, tail, &mut init)?;
            if init[0] != 1 || init[1] != 32 || init[4] != 0 || init[5] != 2 {
                return Err(Error::Malformed);
            }
            let first = Ring::from_descriptor(&init[8..16])?;
            let second = Ring::from_descriptor(&init[16..24])?;
            let (command, message) = match (init[15], init[23]) {
                (0, 1) => (first, second),
                (1, 0) => (second, first),
                _ => return Err(Error::Malformed),
            };
            // A 16-byte request needs a spare word on either side of
            // the wrap marker. Two 16-byte slots alone can deadlock on wrap.
            if command.end - command.start < 36
                || (command.start < message.end && message.start < command.end)
                || !message.contains(tail)
                || !message.contains_or_end(head)
            {
                return Err(Error::Malformed);
            }
            io.write32(MSG_TAIL, head)?;
            return Ok(Self { command, message });
        }
        Err(Error::Timeout)
    }

    fn send(
        &self,
        io: &mut impl RegisterIo,
        command: &[u8; 16],
        polls: usize,
        mut wait: impl FnMut(),
    ) -> Result<(), Error> {
        for _ in 0..polls {
            let head = io.read32(CMD_HEAD)?;
            let tail = io.read32(CMD_TAIL)?;
            if !self.command.contains(head) || !self.command.contains(tail) {
                return Err(Error::Malformed);
            }
            let bytes = command.len() as u32;
            let address = if head < tail && tail - head > bytes
                || head >= tail && self.command.end - head >= bytes + 4
            {
                head
            } else if head >= tail && tail - self.command.start > bytes {
                write_emem(io, head, &[0, 4, 0, 0])?;
                self.command.start
            } else {
                wait();
                continue;
            };
            write_emem(io, address, command)?;
            io.write32(CMD_HEAD, address + bytes)?;
            return Ok(());
        }
        Err(Error::Timeout)
    }

    fn receive(
        &self,
        io: &mut impl RegisterIo,
        falcon: GraphicsFalcon,
        sequence: u8,
        polls: usize,
        mut wait: impl FnMut(),
    ) -> Result<(), Error> {
        for _ in 0..polls {
            let head = io.read32(MSG_HEAD)?;
            let tail = io.read32(MSG_TAIL)?;
            if !self.message.contains_or_end(head) || !self.message.contains_or_end(tail) {
                return Err(Error::Malformed);
            }
            let position = if head < tail {
                self.message.start
            } else {
                tail
            };
            if head == position {
                wait();
                continue;
            }
            let mut reply = [0u8; 16];
            if head - position < reply.len() as u32 {
                return Err(Error::Malformed);
            }
            read_emem(io, position, &mut reply)?;
            check_bootstrap_reply(&reply, falcon, sequence).map_err(Error::Rejected)?;
            io.write32(MSG_TAIL, position + reply.len() as u32)?;
            return Ok(());
        }
        Err(Error::Timeout)
    }
}

/// Requires exclusive access to SEC2 after ACR has installed the GP107 WPR.
/// `wait` is supplied by the hardware owner. After an error the owner must
/// stop the firmware before attempting to use the queues again.
pub fn bootstrap_graphics(
    io: &mut impl RegisterIo,
    polls: usize,
    mut wait: impl FnMut(),
) -> Result<(), Error> {
    let queues = Queues::initialize(io, polls, &mut wait)?;
    for (sequence, falcon) in [GraphicsFalcon::Fecs, GraphicsFalcon::Gpccs]
        .into_iter()
        .enumerate()
    {
        let sequence = sequence as u8;
        queues.send(io, &bootstrap_command(falcon, sequence), polls, &mut wait)?;
        queues.receive(io, falcon, sequence, polls, &mut wait)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sec2 {
        memory: [u8; 256],
        position: usize,
        command_head: u32,
        message_head: u32,
        message_tail: u32,
        started: u8,
    }

    impl Sec2 {
        fn new() -> Self {
            let mut memory = [0; 256];
            let init = &mut memory[0x80..0xa0];
            init[..8].copy_from_slice(&[1, 32, 0, 0, 0, 2, 0, 0]);
            init[8..16].copy_from_slice(&[0, 0, 0, 1, 0x80, 0, 0, 0]);
            init[16..24].copy_from_slice(&[0x80, 0, 0, 1, 0x80, 0, 0, 1]);
            Self {
                memory,
                position: 0,
                command_head: EMEM_BASE,
                message_head: EMEM_BASE + 0xa0,
                message_tail: EMEM_BASE + 0x80,
                started: 0,
            }
        }
    }

    impl RegisterIo for Sec2 {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            Ok(match offset {
                CMD_HEAD | CMD_TAIL => self.command_head,
                MSG_HEAD => self.message_head,
                MSG_TAIL => self.message_tail,
                EMEM_DATA => {
                    let value = u32::from_le_bytes(
                        self.memory[self.position..self.position + 4]
                            .try_into()
                            .unwrap(),
                    );
                    self.position += 4;
                    value
                }
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            })
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            match offset {
                MSG_TAIL => self.message_tail = value,
                EMEM_CONTROL => self.position = (value & 0xffff) as usize,
                EMEM_DATA => {
                    self.memory[self.position..self.position + 4]
                        .copy_from_slice(&value.to_le_bytes());
                    self.position += 4;
                }
                CMD_HEAD => {
                    let start = (self.command_head - EMEM_BASE) as usize;
                    let id = 2 + self.started;
                    assert_eq!(
                        &self.memory[start..start + 16],
                        &[8, 16, 3, self.started, 0, 0, 0, 0, 0, 0, 0, 0, id, 0, 0, 0]
                    );
                    let message = (self.message_head - EMEM_BASE) as usize;
                    self.memory[message..message + 16].copy_from_slice(&[
                        8,
                        16,
                        0,
                        self.started,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        id,
                        0,
                        0,
                        0,
                    ]);
                    self.started += 1;
                    self.message_head += 16;
                    self.command_head = value;
                }
                _ => return Err(NvStatus::INVALID_ARGUMENT),
            }
            Ok(())
        }
    }

    #[test]
    fn gp107_sec2_rejects_a_command_ring_without_wrap_space() {
        let mut controller = Sec2::new();
        controller.memory[0x8c] = 32;
        assert_eq!(
            bootstrap_graphics(&mut controller, 10, || {}),
            Err(Error::Malformed)
        );
        assert_eq!(controller.started, 0);
    }

    #[test]
    fn gp107_sec2_accepts_an_exact_fit_message_reply() {
        // A 64-byte message ring starts at offset 0x80; after the 32-byte init
        // descriptor and the first 16-byte reply, the second reply ends exactly
        // at the ring end (MSG_HEAD == message.end).
        let mut controller = Sec2::new();
        controller.memory[0x94] = 0x40;
        controller.memory[0x95] = 0;
        assert_eq!(bootstrap_graphics(&mut controller, 10, || {}), Ok(()));
        assert_eq!(controller.started, 2);
        assert_eq!(controller.message_head, EMEM_BASE + 0xc0);
        assert_eq!(controller.message_tail, controller.message_head);
    }

    #[test]
    fn gp107_sec2_rejects_one_register_pri_error_cursor() {
        for sentinel in [u32::MAX, 0xbad0_0000] {
            let mut controller = Sec2::new();
            controller.message_head = sentinel;
            assert_eq!(
                bootstrap_graphics(&mut controller, 2, || {}),
                Err(Error::Malformed)
            );
            assert_eq!(controller.started, 0);

            let mut controller = Sec2::new();
            controller.message_tail = sentinel;
            assert_eq!(
                bootstrap_graphics(&mut controller, 2, || {}),
                Err(Error::Malformed)
            );
            assert_eq!(controller.started, 0);
        }
    }

    #[test]
    fn gp107_sec2_rejects_both_register_pri_error_cursors() {
        const SENTINELS: [u32; 2] = [u32::MAX, 0xbad0_0000];
        for head in SENTINELS {
            for tail in SENTINELS {
                let mut controller = Sec2::new();
                controller.message_head = head;
                controller.message_tail = tail;
                assert_eq!(
                    bootstrap_graphics(&mut controller, 2, || {}),
                    Err(Error::Malformed)
                );
                assert_eq!(controller.started, 0);
            }
        }
    }

    #[test]
    fn gp107_sec2_bootstraps_fecs_then_gpccs() {
        let mut controller = Sec2::new();
        assert_eq!(bootstrap_graphics(&mut controller, 10, || {}), Ok(()));
        assert_eq!(controller.started, 2);
        assert_eq!(controller.message_tail, controller.message_head);

        let mut controller = Sec2::new();
        controller.memory[0x85] = 3;
        assert_eq!(
            bootstrap_graphics(&mut controller, 10, || {}),
            Err(Error::Malformed)
        );
        assert_eq!(controller.started, 0);
        assert_eq!(controller.message_tail, EMEM_BASE + 0x80);

        let mut controller = Sec2::new();
        controller.message_head = controller.message_tail;
        assert_eq!(
            bootstrap_graphics(&mut controller, 2, || {}),
            Err(Error::Timeout)
        );
    }
}
