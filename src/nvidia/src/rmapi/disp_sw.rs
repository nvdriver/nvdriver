//! `GF100_DISP_SW` (`0x9072`): the software object with which OpenGL has a channel report or wait for the vertical blank.
//!
//! OpenGL makes four of them on its graphics channel (one per head) and sends their methods on a software subchannel, from
//! where [`crate::fifo::sw_method`] takes them. A method that is not executed stops the channel for good, so without this
//! no OpenGL or Vulkan command ever completes.
//!
//! Rules from stock 580.178.04 [A]: constructor `_nv026072rm`, the IDs `_nv040018rm`, the dispatch `_nv028254rm`, the
//! methods `_nv019488rm` and `_nv019492rm` to `_nv019498rm`, the vertical blank callbacks `_nv019490rm` (notification) and
//! `_nv019491rm` (semaphore). Stock's statuses are not told apart: each of them ends the channel with RC error 32.
//!
//! stock divergence SD-283: a notification or release for the next vertical blank is done at once, also when the head
//! shows a picture. Stock does that only for a head without vertical blank interrupts (`_nv041457rm`).
use crate::fifo::sw_method::{Batch, Method};
use crate::le;
use crate::rmapi::channel::{Engine, Notifier};
use crate::rmapi::channel_image as image;
use crate::rmapi::event;
use crate::rmapi::gpu::GpuClasses;
use crate::rmapi::memory::OsMemory;
use crate::rmapi::slab::{DefaultAlloc, RmAlloc, Slab};
use nv_rs_abi::NvStatus;

pub const CLASS: u32 = 0x9072;
/// `NV9072_ALLOCATION_PARAMETERS`: logicalHeadId, displayMask, caps.
pub const PARAMS: usize = 12;
/// `NV2080_ENGINE_TYPE_SW`.
const ENGINE_TYPE: u32 = 0x22;
/// `NV9072_NOTIFIERS_NOTIFY_ON_VBLANK`: the notification written and the index of the events posted.
const NOTIFIER: u32 = 9;
/// Bytes of a notification, and of a semaphore with its release time.
const RECORD: u64 = 16;

/// The channel stops with RC error 32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Object {
    client: u32,
    handle: u32,
    /// The channel it was made on.
    channel: u32,
    /// Names it in `SET_OBJECT`.
    id: u16,
    /// Bit `n`: bound to subchannel `n`.
    subchannels: u8,
    notifier: u64,
    semaphore: u64,
    semaphore_high_set: bool,
    /// A release without a semaphore address was asked for: it stays due, and no semaphore method is taken any more.
    release_stuck: bool,
    release_value: u32,
}

/// What a method asks for beyond the state of its object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    None,
    /// The semaphore has to be mapped.
    Check {
        semaphore: u64,
    },
    /// `notifier` 0: only the events.
    Notify {
        notifier: u64,
        awaken: bool,
    },
    Release {
        semaphore: u64,
        value: u32,
    },
}

impl Object {
    fn execute(&mut self, address: u16, data: u32) -> Result<Effect, Refused> {
        let (high, low) = (data <= 0xff, data & 3 == 0);
        match address {
            // NO_OPERATION
            0x100 => {}
            // The notifier array's address
            0x104 if high => {
                self.notifier = u64::from(data) << 32 | self.notifier & 0xffff_ffff;
            }
            0x108 if low => self.notifier = self.notifier >> 32 << 32 | u64::from(data),
            // Notify at the vertical blank
            0x10c => {
                return Ok(Effect::Notify {
                    notifier: self.notifier,
                    awaken: data & 1 != 0,
                });
            }
            // The semaphore's address
            0x1b00 if high && !self.release_stuck => {
                self.semaphore = u64::from(data) << 32;
                self.semaphore_high_set = true;
            }
            0x1b04 if low && !self.release_stuck && self.semaphore_high_set => {
                self.semaphore |= u64::from(data);
                return Ok(Effect::Check {
                    semaphore: self.semaphore,
                });
            }
            0x1b08 if !self.release_stuck => self.release_value = data,
            // Release the semaphore at the vertical blank
            0x1b0c if self.semaphore_high_set => {
                return Ok(Effect::Release {
                    semaphore: self.semaphore,
                    value: self.release_value,
                });
            }
            0x1b0c => self.release_stuck = true,
            // The number of vertical blanks from one release to the next (SD-283: not waited for)
            0x1b10 if !self.release_stuck => {}
            _ => return Err(Refused),
        }
        Ok(Effect::None)
    }
}

pub struct Table<A: RmAlloc = DefaultAlloc>(Slab<Object, 0, A>);

impl<A: RmAlloc> Default for Table<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: RmAlloc> Table<A> {
    pub const fn new() -> Self {
        Self(Slab::new())
    }

    fn on_channel(&mut self, client: u32, channel: u32) -> impl Iterator<Item = &mut Object> {
        self.0
            .iter_mut()
            .flatten()
            .filter(move |object| object.client == client && object.channel == channel)
    }

    /// Adds the object `handle` on `channel`, whose last ID is `last_id`. False when no ID or no memory is left.
    pub fn add(&mut self, client: u32, handle: u32, channel: u32, last_id: &mut u16) -> bool {
        // The next ID that no other object of the channel has, and not 0.
        let mut id = *last_id;
        loop {
            id = id.wrapping_add(1);
            if id == *last_id {
                return false;
            }
            if id != 0
                && self
                    .on_channel(client, channel)
                    .all(|object| object.id != id)
            {
                break;
            }
        }
        *last_id = id;
        self.0
            .insert(Object {
                client,
                handle,
                channel,
                id,
                subchannels: 0,
                notifier: 0,
                semaphore: 0,
                semaphore_high_set: false,
                release_stuck: false,
                release_value: 0,
            })
            .is_some()
    }

    pub fn free(&mut self, client: u32, handle: u32) {
        let slot = self
            .0
            .iter()
            .position(|slot| slot.is_some_and(|o| o.client == client && o.handle == handle));
        if let Some(slot) = slot {
            self.0.clear_slot(slot);
        }
    }

    /// The reply of `NV906F_CTRL_GET_CLASS_ENGINEID` (`0x906f0101`) when `params` name one of these objects: its ID, class
    /// and engine.
    pub fn class_engine_id(&mut self, client: u32, channel: u32, params: &mut [u8]) -> bool {
        if params.len() < 16 {
            return false;
        }
        let handle = le::u32(params, 0);
        let Some(object) = self
            .on_channel(client, channel)
            .find(|o| o.handle == handle)
        else {
            return false;
        };
        le::set::u32(params, 4, u32::from(object.id));
        le::set::u32(params, 8, CLASS);
        le::set::u32(params, 12, ENGINE_TYPE);
        true
    }

    /// `SET_OBJECT`: binds the object that `data` names, by its ID or class or as the first (0), to a subchannel.
    fn bind(
        &mut self,
        client: u32,
        channel: u32,
        subchannel: u8,
        data: u32,
    ) -> Result<(), Refused> {
        let name = data & 0xffff;
        let id = self
            .on_channel(client, channel)
            .find(|object| name == 0 || name == CLASS || name == u32::from(object.id))
            .ok_or(Refused)?
            .id;
        for object in self.on_channel(client, channel) {
            object.subchannels &= !(1 << subchannel);
            object.subchannels |= u8::from(object.id == id) << subchannel;
        }
        Ok(())
    }
}

/// The channel that sent a method, and where it did.
#[derive(Clone, Copy)]
struct Sender {
    gpu: u32,
    client: u32,
    channel: u32,
    /// The identity of its address space (`DmaMapRecord::space_id`).
    space: u64,
}

impl<const N: usize, A: RmAlloc> GpuClasses<N, A> {
    /// Executes the methods that `batch` holds from a channel of `gpu`; `post` posts an event. Returns the instance block
    /// of the channel when it has to stop with RC error 32.
    pub fn run_sw_methods(
        &mut self,
        engine: &mut dyn Engine,
        os: &mut dyn OsMemory,
        gpu: u32,
        batch: &Batch,
        post: &mut dyn FnMut(&event::Table<A>, &event::Event),
    ) -> Option<u64> {
        let channel = self.channels.channel_by_id(gpu, batch.channel)?;
        let instance = channel.instance.address;
        let sender = Sender {
            gpu,
            client: channel.client,
            channel: channel.handle,
            space: channel.space_identity(),
        };
        let mut refused = false;
        for method in batch.methods() {
            refused |= self
                .run_sw_method(engine, os, sender, method, post)
                .is_err();
        }
        refused.then_some(instance)
    }

    fn run_sw_method(
        &mut self,
        engine: &mut dyn Engine,
        os: &mut dyn OsMemory,
        sender: Sender,
        method: Method,
        post: &mut dyn FnMut(&event::Table<A>, &event::Event),
    ) -> Result<(), Refused> {
        let (client, channel, gpu) = (sender.client, sender.channel, sender.gpu);
        if method.address == 0 {
            return self
                .disp_sw
                .bind(client, channel, method.subchannel, method.data);
        }
        let object = self
            .disp_sw
            .on_channel(client, channel)
            .find(|object| object.subchannels >> method.subchannel & 1 != 0)
            .ok_or(Refused)?;
        let source = object.handle;
        // Stock does not report a notification or release that it cannot write.
        match object.execute(method.address, method.data)? {
            Effect::None => {}
            Effect::Check { semaphore } => {
                self.kernel_mapping(gpu, sender.space, semaphore, RECORD)
                    .ok_or(Refused)?;
            }
            Effect::Notify { notifier, awaken } => {
                if notifier != 0 {
                    let record = notifier + u64::from(NOTIFIER) * RECORD;
                    let _ = self.write_record(engine, os, sender, record, |[high, low]| {
                        image::notification(0, [low, high], 0, 0, 0)
                    });
                }
                if awaken {
                    for event in self.events.events.iter().flatten().filter(|event| {
                        event.client == client
                            && event.source == source
                            && event.notify_index & event::NOTIFY_INDEX_MASK == NOTIFIER
                    }) {
                        post(&self.events, event);
                    }
                }
            }
            Effect::Release { semaphore, value } => {
                let _ = self.write_record(engine, os, sender, semaphore, |[high, low]| {
                    [(8, low, 4), (12, high, 4), (0, value, 4)]
                });
            }
        }
        Ok(())
    }

    /// Writes a record with the GPU's time at `va` of the sender. Without a kernel mapping nothing is written.
    fn write_record<const W: usize>(
        &mut self,
        engine: &mut dyn Engine,
        os: &mut dyn OsMemory,
        sender: Sender,
        va: u64,
        writes: impl FnOnce([u32; 2]) -> [(u64, u32, usize); W],
    ) -> Option<NvStatus> {
        let memory: Notifier = self.kernel_mapping(sender.gpu, sender.space, va, RECORD)??;
        Some(memory.store(engine, os, sender.gpu, |engine| {
            writes(engine.timestamp(sender.gpu))
        }))
    }
}
