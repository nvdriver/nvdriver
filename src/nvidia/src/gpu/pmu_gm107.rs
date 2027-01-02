//! The PMU of a GM107 after its start: the first message, commands, and the stop, as 580.178.04
//! does them.
//!
//! The program of a GM107 has its queues in its own memory (`pmu_queue`, `pmu_reply`), not in the
//! super surface as the later programs do (`pmu_fbq`). `_nv052160rm` gives a GM107 the same queue
//! registers as a GM200. This module joins the parts that exist for these queues:
//!
//! * [`Session::service`] is one pass of the interrupt service (`pmu_irq`). The first message
//!   tells where the queues and the command memory are.
//! * [`Session::execute`] sends one command and waits for its reply.
//! * [`Session::stop`] sends the detach command (`_nv052000rm`), masks the message interrupt,
//!   and takes the address space away from the Falcon (`_nv052303rm`).
//!
//! The tests replay the first message and the stop of a GTX 750 Ti from a recording.
//!
//! Stock divergence SD-5685: what stock writes into the page tables at the stop is left out,
//! because the tables are not used again, and a stop that fails ends with a reset of the engine.
use super::{
    pmu_dmem::{self, messages_queued},
    pmu_i2c::CarveLayout,
    pmu_init::{self, Init, MAX_FRAME},
    pmu_irq::{self, Handlers, Messages},
    pmu_ls_start::{
        unsigned::{self, Program},
        Io, HWCFG, INVALID_STATE, TIMEOUT,
    },
    pmu_queue::{Publisher, GM200_QUEUES},
    pmu_reply::{self, firmware_status, Message},
    pmu_sequence::{self, Request, Sequences, Ticket},
    pmu_space_gm107::{Tables, ROOT_BYTES},
    pmu_unload::{
        self, DETACH_BYTES, DETACH_WAIT_LINE, DETACH_WAIT_OFFSET, FUNCTION_DETACH, IRQMCLR,
        MESSAGE_INTERRUPT, UNIT_MANAGEMENT,
    },
    pmu_wait::REPLY_WAIT_LINE,
};
use core::cell::RefCell;
use nv_rs_abi::NvStatus;

/// The bundle of the program in `gm20x.fw`, and the tags of its layout record and its image.
pub const BUNDLE: u32 = 0x114_37b8;
pub const TAG_LAYOUT: u32 = 0x12;
pub const TAG_IMAGE: u32 = 0x23;

/// The sizes of the image and of the super surface (`_nv052179rm` for chip 0x18).
pub const IMAGE_BYTES: u32 = 0x1_d700;
pub const SURFACE_BYTES: u32 = 0x7_9500;

/// Where the driver puts what the PMU uses. All of it is in the part of the video memory that the
/// P4 session uses on its chip ([`CarveLayout`]). Stock has the instance block and one more buffer
/// in system memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    base: u64,
}

impl Layout {
    const ROOT: u64 = 0x2_0000;
    const INSTANCE: u64 = Self::ROOT + ROOT_BYTES;
    const TABLE: u64 = 0x2_8000;
    const SURFACE: u64 = 0x3_0000;
    /// The 4 KiB pages of the image and of the surface.
    pub const PAGES: u64 = (IMAGE_BYTES.div_ceil(0x1000) + SURFACE_BYTES.div_ceil(0x1000)) as u64;
    /// What follows the image: the root, the instance block, the table and the surface. The
    /// driver fills it with zeros before it writes the tables.
    pub const ZEROED_BYTES: u64 =
        Self::SURFACE + SURFACE_BYTES.next_multiple_of(0x1000) as u64 - Self::ROOT;

    pub const fn new(carve: &CarveLayout) -> Self {
        Self {
            base: carve.wpr_shadow(),
        }
    }
    pub const fn image(&self) -> u64 {
        self.base
    }
    pub const fn root(&self) -> u64 {
        self.base + Self::ROOT
    }
    pub const fn instance(&self) -> u64 {
        self.base + Self::INSTANCE
    }
    pub const fn table(&self) -> u64 {
        self.base + Self::TABLE
    }
    pub const fn surface(&self) -> u64 {
        self.base + Self::SURFACE
    }
    pub fn tables(&self) -> Option<Tables> {
        Tables::new(self.root(), self.table(), Self::PAGES)
    }
}

/// The driver writes this status before it sends a command (`_nv052461rm`).
const STATUS_PRESET: u8 = super::pmu_fbq::STATUS_PRESET;
/// Queue 0 is for urgent commands. Stock sends the detach command there.
const URGENT: u8 = 0;
/// Where the program puts the status of a command in the reply.
const REPLY_STATUS: usize = 5;
/// More messages than the 128 bytes of the queue hold.
const MESSAGES_PER_PASS: u32 = 32;
/// Unit and function of an event in its frame.
const EVENT: core::ops::Range<usize> = 5..7;

/// What the driver knows about one start of the program.
pub struct Session {
    init: Option<Init>,
    publisher: Publisher,
    bootstrap: pmu_init::Receiver,
    replies: pmu_reply::Receiver,
    interrupt: pmu_irq::Service,
    detached: bool,
    /// Events that no code waits for.
    pub other_events: u32,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            init: None,
            publisher: Publisher::new(GM200_QUEUES),
            bootstrap: pmu_init::Receiver::default(),
            replies: pmu_reply::Receiver::default(),
            interrupt: pmu_irq::Service::default(),
            detached: false,
            other_events: 0,
        }
    }
}

/// The big parts of a [`Session`], which the stack of the kernel has no room for. One session
/// uses the same buffers from its start to its stop. Memory with only zeros is valid here, and is
/// what a new session needs.
pub struct Buffers {
    sequences: Sequences,
    frame: [u8; MAX_FRAME],
}

/// How [`Session::stop`] ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stopped {
    /// The program answered the detach command and no longer uses the memory of the driver.
    Detached,
    /// The engine was reset, with the status that made this necessary.
    Reset(NvStatus),
}

/// The command that a caller waits for.
struct Waiting<'a> {
    ticket: Ticket,
    reply: &'a mut [u8],
    done: bool,
}

impl Session {
    /// Whether the first message came.
    pub fn is_ready(&self) -> bool {
        self.init.is_some()
    }

    /// One pass of the interrupt service. An error stays: only a stop makes sense after it.
    pub fn service<S: Io>(&mut self, io: &mut S, buffers: &mut Buffers) -> Result<(), NvStatus> {
        self.pass(io, buffers, None)
    }

    fn pass<S: Io>(
        &mut self,
        io: &mut S,
        buffers: &mut Buffers,
        waiting: Option<&mut Waiting<'_>>,
    ) -> Result<(), NvStatus> {
        let Self {
            init,
            bootstrap,
            replies,
            interrupt,
            detached,
            other_events,
            ..
        } = self;
        // The service and the message function use the registers in turn.
        let io = RefCell::new(io);
        let mut messages = Port {
            io: &io,
            init,
            sequences: &mut buffers.sequences,
            bootstrap,
            replies,
            detached,
            other_events,
            frame: &mut buffers.frame,
            waiting,
        };
        interrupt
            .run(&mut Shared(&io), &mut Halted, &mut messages)
            .map(drop)
            .map_err(pmu_irq::Error::status)
    }

    /// Sends `request` and puts the reply in its place. The result is the status of the program.
    /// A time that runs out cancels the command; a late reply then only frees its memory.
    pub fn execute<S: Io>(
        &mut self,
        io: &mut S,
        buffers: &mut Buffers,
        queue: u8,
        request: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        let init = self.init.as_mut().ok_or(INVALID_STATE)?;
        *request
            .get_mut(REPLY_STATUS - 1)
            .ok_or(NvStatus::INVALID_ARGUMENT)? = STATUS_PRESET;
        let submitted = buffers
            .sequences
            .submit(
                init,
                &mut self.publisher,
                &mut Shared(&RefCell::new(&mut *io)),
                Request {
                    queue,
                    payload: request,
                    output_bytes: 0,
                },
            )
            .map_err(submit_status)?;
        let mut waiting = Waiting {
            ticket: submitted.ticket,
            reply: request,
            done: false,
        };
        let mut timeout = io.timeout_start()?;
        loop {
            self.pass(io, buffers, Some(&mut waiting))?;
            if waiting.done {
                let status = waiting.reply.get(REPLY_STATUS).ok_or(INVALID_STATE)?;
                return Ok(firmware_status(*status));
            }
            let status = io.timeout_check(&mut timeout, REPLY_WAIT_LINE)?;
            if status != NvStatus::OK {
                buffers.sequences.cancel(submitted.ticket)?;
                return Ok(status);
            }
        }
    }

    /// Stops the program. After `Ok` the Falcon uses no memory of the driver.
    pub fn stop<S: Io>(
        &mut self,
        io: &mut S,
        buffers: &mut Buffers,
        program: &Program,
    ) -> Result<Stopped, NvStatus> {
        let status = match self.detach(io, buffers) {
            Ok(NvStatus::OK) => return Ok(Stopped::Detached),
            Ok(status) | Err(status) => status,
        };
        match unsigned::reset(io, program)? {
            NvStatus::OK => Ok(Stopped::Reset(status)),
            failed => Err(failed),
        }
    }

    fn detach<S: Io>(&mut self, io: &mut S, buffers: &mut Buffers) -> Result<NvStatus, NvStatus> {
        const { assert!(DETACH_WAIT_OFFSET < DETACH_BYTES) };
        if self.init.is_none() {
            return Ok(INVALID_STATE);
        }
        self.detached = false;
        let mut request = pmu_unload::detach_request();
        let status = self.execute(io, buffers, URGENT, &mut request)?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        if request[DETACH_WAIT_OFFSET] != 0 {
            let mut timeout = io.timeout_start()?;
            while !self.detached {
                let status = io.timeout_check(&mut timeout, DETACH_WAIT_LINE)?;
                if status != NvStatus::OK {
                    return Ok(status);
                }
                self.service(io, buffers)?;
            }
        }
        io.write32(IRQMCLR, MESSAGE_INTERRUPT)?;
        unsigned::unbind(io)
    }
}

const fn submit_status(error: pmu_sequence::Error) -> NvStatus {
    use pmu_sequence::Error;
    match error {
        Error::Rejected(status)
        | Error::PublisherFaulted(status)
        | Error::InFlight(_, status)
        | Error::HeadUncertain(_, status) => status,
        Error::SequencesBusy | Error::MemoryBusy | Error::QueueFull | Error::DeadlineExpired => {
            TIMEOUT
        }
    }
}

/// The register with the start of the protected data memory, in units of 256 bytes.
const PROTECTED_START: u32 = 0x10a268;
/// The end of the 64 KiB that the data port can address.
const NOTHING_PROTECTED: u32 = 0x100;

/// The registers for the service and for the message function, which never use them at once.
///
/// The Falcon of a GM107 has no protected data memory, and stock does not read
/// [`PROTECTED_START`] there. The shared queue code asks for it on every chip, so the answer
/// comes from here.
struct Shared<'a, 'b, S>(&'a RefCell<&'b mut S>);

impl<S: Io> super::registers::RegisterIo for Shared<'_, '_, S> {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        if offset == PROTECTED_START {
            return Ok(NOTHING_PROTECTED);
        }
        let mut io = self.0.try_borrow_mut().map_err(|_| INVALID_STATE)?;
        io.read32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        let mut io = self.0.try_borrow_mut().map_err(|_| INVALID_STATE)?;
        io.write32(offset, value)
    }
}

/// Interrupts 4 and 5 say that the Falcon halted or got an error: the session is over.
struct Halted;

impl Handlers for Halted {
    fn service_bit_5(&mut self) -> Result<(), NvStatus> {
        Err(INVALID_STATE)
    }
    fn service_bit_4(&mut self) -> Result<(), NvStatus> {
        Err(INVALID_STATE)
    }
    fn report_mailbox_marker(&mut self) {}
}

struct Port<'a, 'b, 'c, S> {
    io: &'a RefCell<&'b mut S>,
    init: &'a mut Option<Init>,
    sequences: &'a mut Sequences,
    bootstrap: &'a mut pmu_init::Receiver,
    replies: &'a mut pmu_reply::Receiver,
    detached: &'a mut bool,
    other_events: &'a mut u32,
    frame: &'a mut [u8; MAX_FRAME],
    waiting: Option<&'a mut Waiting<'c>>,
}

impl<S: Io> Messages for Port<'_, '_, '_, S> {
    fn dispatch(&mut self) -> Result<(), pmu_irq::Error> {
        let mut registers = Shared(self.io);
        let Some(init) = self.init.as_mut() else {
            let hwcfg = super::registers::RegisterIo::read32(&mut registers, HWCFG)
                .map_err(pmu_irq::Error::Access)?;
            let bytes = super::wpr_blob::dmem_bytes(hwcfg);
            let init = pmu_dmem::receive_init(self.bootstrap, &mut registers, bytes, self.frame)
                .map_err(pmu_irq::Error::Bootstrap)?;
            *self.init = Some(init);
            return Ok(());
        };
        let failed = pmu_irq::Error::Handler;
        let messages = init.queues[2];
        // A program that never stops sending must not keep the register lock. The service sets the
        // interrupt again when messages are left.
        for _ in 0..MESSAGES_PER_PASS {
            let received = self.replies.receive(&mut registers, messages, self.frame);
            let Some(message) = received.map_err(failed)? else {
                break;
            };
            match pmu_reply::classify(message).map_err(failed)? {
                Message::Command { sequence, flags } => {
                    let memory = &mut init.command_memory;
                    let waiting = self.waiting.as_mut().filter(|waiting| {
                        waiting.ticket.sequence == sequence
                            && !self.sequences.is_cancelled(sequence)
                    });
                    if let Some(waiting) = waiting {
                        self.sequences
                            .read_reply(&mut registers, memory, sequence, flags, waiting.reply)
                            .map_err(failed)?;
                        waiting.done = true;
                    }
                    self.sequences
                        .retire(memory, sequence, |_| Ok(()))
                        .map_err(failed)?;
                }
                Message::Event(event) => {
                    if event.get(EVENT) == Some(&[UNIT_MANAGEMENT, FUNCTION_DETACH]) {
                        *self.detached = true;
                    } else {
                        *self.other_events = self.other_events.wrapping_add(1);
                    }
                }
            }
        }
        Ok(())
    }

    fn queued(&mut self) -> Result<bool, NvStatus> {
        messages_queued(&mut Shared(self.io))
    }
}

#[cfg(test)]
#[path = "pmu_gm107_tests.rs"]
mod tests;
