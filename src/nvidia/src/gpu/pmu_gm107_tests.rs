//! The expected accesses are from a recording of NVIDIA's driver on a GTX 750 Ti.
use super::*;
use crate::gpu::legacy_hal::chip::ChipId;
use crate::gpu::pmu_bar2::Memory;
use crate::gpu::pmu_i2c::ReservedRange;
use crate::gpu::pmu_ls_start::{self, unsigned::InstanceMemory};
use crate::gpu::pmu_queue::Publisher;
extern crate std;
use std::{collections::BTreeMap, format, string::String, vec, vec::Vec};

const FIRST: &str = include_str!("pmu_gm107/first_message.txt");
const STOP: &str = include_str!("pmu_gm107/stop.txt");
/// `HWCFG` in the same recording: 32 KiB of code memory and 24 KiB of data memory.
const HWCFG_READ: &str = "r:10a108:400cc080";

#[derive(Debug, PartialEq, Clone, Copy)]
struct Access(bool, u32, u32);

fn accesses(text: &str) -> Vec<Access> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(|word| {
            let mut parts = word.split(':');
            let write = parts.next() == Some("w");
            let mut number = || u32::from_str_radix(parts.next().unwrap(), 16).unwrap();
            Access(write, number(), number())
        })
        .collect()
}

/// Gives the values of a list of accesses, and wants exactly these accesses in this order.
/// After the list, `after` answers the reads.
struct Player {
    list: std::collections::VecDeque<Access>,
    after: BTreeMap<u32, u32>,
    extra: Vec<Access>,
    checks: u32,
    limit: u32,
}

impl Player {
    fn new(list: Vec<Access>) -> Self {
        Self {
            list: list.into(),
            after: BTreeMap::new(),
            extra: vec![],
            checks: 0,
            limit: 3,
        }
    }
    fn next(&mut self, write: bool, offset: u32, value: u32) -> u32 {
        let Some(want) = self.list.pop_front() else {
            let value = if write {
                if offset == 0x200 {
                    self.after.insert(offset, value);
                }
                value
            } else {
                *self.after.get(&offset).unwrap_or(&0)
            };
            self.extra.push(Access(write, offset, value));
            return value;
        };
        let got = Access(write, offset, if write { value } else { want.2 });
        assert_eq!(got, want, "{} left", self.list.len());
        want.2
    }
}

impl Io for Player {
    type Timeout = ();
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        Ok(self.next(false, offset, 0))
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.next(true, offset, value);
        Ok(())
    }
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.checks = 0;
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        self.checks += 1;
        Ok(if self.checks > self.limit {
            TIMEOUT
        } else {
            NvStatus::OK
        })
    }
    fn gpu_section(&mut self, _: bool) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn feature_state(&mut self, _: u32, _: u32) -> Result<u32, NvStatus> {
        unreachable!()
    }
    fn record_feature(&mut self, _: u32, _: u32, _: bool) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn vbios_slot_238(&mut self, _: u32) -> Result<u32, NvStatus> {
        unreachable!()
    }
    fn gcx_slot_30(&mut self) -> Result<NvStatus, NvStatus> {
        unreachable!()
    }
    fn page_size(&mut self, _: pmu_ls_start::Memory) -> Result<NvStatus, NvStatus> {
        unreachable!()
    }
    fn address_space_map(
        &mut self,
        _: pmu_ls_start::Memory,
    ) -> Result<Result<u64, NvStatus>, NvStatus> {
        unreachable!()
    }
    fn instance_block_init(&mut self) -> Result<NvStatus, NvStatus> {
        unreachable!()
    }
    fn bus_flush(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
    fn surface_store_address(&mut self, _: u64) -> Result<bool, NvStatus> {
        unreachable!()
    }
    fn clock_frequency_khz(&mut self) -> Result<Result<u32, NvStatus>, NvStatus> {
        unreachable!()
    }
    fn fuse_slot_150(&mut self) -> Result<(NvStatus, bool), NvStatus> {
        unreachable!()
    }
    fn state_dump(&mut self) -> Result<(), NvStatus> {
        unreachable!()
    }
}

/// The first message, with the size of the data memory that this driver reads before it, and the
/// end of the pass: stock sends its first commands before it clears the interrupt.
fn first_message() -> Vec<Access> {
    let mut list = accesses(FIRST);
    list.insert(4, accesses(HWCFG_READ)[0]);
    list.extend(accesses("w:10a004:40 r:10a4c8:57bc r:10a4cc:57bc"));
    list
}

/// A session with its buffers.
struct Owned(Session, Buffers);

impl Owned {
    fn service(&mut self, io: &mut Player) -> Result<(), NvStatus> {
        self.0.service(io, &mut self.1)
    }
    fn execute(
        &mut self,
        io: &mut Player,
        queue: u8,
        request: &mut [u8],
    ) -> Result<NvStatus, NvStatus> {
        self.0.execute(io, &mut self.1, queue, request)
    }
    fn stop(&mut self, io: &mut Player, program: &Program) -> Result<Stopped, NvStatus> {
        self.0.stop(io, &mut self.1, program)
    }
}

fn new() -> Owned {
    let buffers = Buffers {
        sequences: Sequences::default(),
        frame: [0; MAX_FRAME],
    };
    Owned(Session::default(), buffers)
}

fn ready() -> Owned {
    let mut session = new();
    let mut player = Player::new(first_message());
    session.service(&mut player).unwrap();
    assert!(player.list.is_empty() && player.extra.is_empty());
    session
}

/// As [`ready`], after the number of commands that stock sent before its last one.
fn used() -> Owned {
    let mut session = ready();
    let publisher = Publisher::new(GM200_QUEUES);
    for _ in 1..0x31 {
        let request = Request {
            queue: 0,
            payload: &[0, 1],
            output_bytes: 0,
        };
        let pending = session.1.sequences.begin(&publisher, request).ok().unwrap();
        let memory = &mut session.0.init.as_mut().unwrap().command_memory;
        session.1.sequences.discard(memory, pending).unwrap();
    }
    session
}

fn program() -> Program {
    let mut record = vec![0; 0x294];
    for (offset, value) in [
        (0x08, 4),
        (0x0c, 0x249_8436),
        (0x58, 0x107),
        (0x5c, 0x5e00),
        (0x60, 0x5e00),
        (0x64, 0x200),
        (0x68, 0x1_d500),
        (0x7c, 0x260c),
        (0x80, 0x1_7d00),
        (0x84, 0x17c8),
    ] {
        crate::le::idx::put_u32(&mut record, offset, value);
    }
    let memory = InstanceMemory::Framebuffer;
    Program::new(&record, 0x800_0000, 0x1_d700, memory, 0xff5f_a000).unwrap()
}

#[test]
fn the_memory_has_no_overlap_and_fits() {
    const MIB: u64 = 1 << 20;
    let carve = CarveLayout::from_vram(Some(2048 * MIB), 2048 * MIB, &[], &[]).unwrap();
    let layout = Layout::new(&carve);
    let table = crate::gpu::pmu_space_gm107::table_for(Layout::PAGES)
        .unwrap()
        .0;
    let parts = [
        (layout.image(), u64::from(IMAGE_BYTES)),
        (layout.root(), ROOT_BYTES),
        (layout.instance(), 0x1000),
        (layout.table(), table),
        (layout.surface(), u64::from(SURFACE_BYTES)),
    ];
    assert!(parts.is_sorted_by(|a, b| a.0 + a.1 <= b.0));
    let end = layout.surface() + u64::from(SURFACE_BYTES);
    assert!(end <= carve.end() && end <= layout.root() + Layout::ZEROED_BYTES);
    // The image and the surface take the whole table and no more than it has.
    let mut tables = layout.tables().unwrap();
    let image = tables
        .map(Memory::Framebuffer, layout.image(), IMAGE_BYTES.into())
        .unwrap();
    assert_eq!((image.va, image.count()), (0x800_0000, 0x1e));
    let surface = tables.map(Memory::Framebuffer, layout.surface(), SURFACE_BYTES.into());
    let surface = surface.unwrap();
    // As in the recording.
    assert_eq!(
        (surface.va, surface.last().unwrap().0),
        (0x801_e000, 0x97 * 8)
    );
}

/// The driver gives out the memory between the end of the heap and the cursor, and the heap to
/// its clients. What the PMU uses is above both, on the sizes that a GM107 has.
#[test]
fn the_memory_is_above_what_the_driver_gives_out() {
    for gib in [1, 2, 4, 8] {
        let bytes = gib << 30;
        let (cursor, _, last) = crate::mmu::vram::legacy_vram_window(ChipId::Gm107, bytes);
        let heap = ReservedRange {
            base: 0,
            bytes: last + 1,
        };
        let carve = CarveLayout::from_vram(Some(bytes), bytes, &[], &[heap]).unwrap();
        assert!(cursor <= Layout::new(&carve).image(), "{gib} GiB");
    }
}

#[test]
fn the_first_message_tells_the_queues_of_the_recording() {
    let session = ready();
    assert!(session.0.is_ready());
    let init = session.0.init.as_ref().unwrap();
    let queues = init
        .queues
        .map(|queue| (queue.index, queue.offset, queue.bytes));
    assert_eq!(
        queues,
        [(0, 0x5680, 0x80), (1, 0x5700, 0x80), (2, 0x5780, 0x80)]
    );
    assert_eq!(init.falcon_value, 0xeb4);
}

#[test]
fn without_a_message_a_pass_reads_three_registers() {
    let mut session = new();
    let mut player = Player::new(accesses("r:10a008:0 r:10a018:3871 r:10a01c:10072"));
    assert_eq!(session.service(&mut player), Ok(()));
    assert!(!session.0.is_ready() && player.list.is_empty() && player.extra.is_empty());
}

#[test]
fn the_stop_makes_the_recorded_accesses() {
    let mut session = used();
    let mut player = Player::new(accesses(STOP));
    assert_eq!(session.stop(&mut player, &program()), Ok(Stopped::Detached));
    assert!(player.list.is_empty() && player.extra.is_empty());
}

/// The accesses of a reset with the memory interface off (0x2240c is 0), so without the wait
/// for the memory requests.
const RESET: &str = "r:200:2000 w:10a014:ffff r:2240c:0 r:1221fc:0 r:200:2000 w:200:0 r:200:0 \
     r:200:0 r:1221fc:0 r:200:0 w:200:2000 r:200:2000";

fn reset_follows(session: &mut Owned, list: Vec<Access>, status: u32) {
    let mut player = Player::new(list);
    player.after.insert(0x200, 0x2000);
    // The message queue is empty.
    player.after.insert(0x10a4c8, 0x57c8);
    player.after.insert(0x10a4cc, 0x57c8);
    let stopped = session.stop(&mut player, &program());
    assert_eq!(stopped, Ok(Stopped::Reset(NvStatus(status))));
    let reset = accesses(RESET);
    assert!(player.extra.ends_with(&reset), "{:x?}", player.extra);
}

#[test]
fn a_program_that_never_answered_is_reset() {
    let mut player = Player::new(vec![]);
    player.after.insert(0x200, 0x2000);
    let stopped = new().stop(&mut player, &program());
    assert_eq!(stopped, Ok(Stopped::Reset(INVALID_STATE)));
    assert_eq!(player.extra, accesses(RESET));
}

#[test]
fn a_detach_without_a_reply_ends_with_a_reset() {
    let sent = accesses(STOP)[..14].to_vec();
    assert_eq!(sent.last(), Some(&Access(true, 0x10a4a0, 0x5698)));
    reset_follows(&mut used(), sent, 0x65);
}

#[test]
fn a_detach_without_its_event_ends_with_a_reset() {
    // The reply came, and the queue ends behind it.
    let mut list = accesses(STOP);
    let end = list
        .iter()
        .position(|access| *access == Access(true, 0x10a4cc, 0x57c8));
    list.truncate(end.unwrap() + 7);
    for access in &mut list {
        if access.1 == 0x10a4c8 {
            access.2 = 0x57c8;
        }
    }
    reset_follows(&mut used(), list, 0x65);
}

#[test]
fn a_detach_that_the_program_refuses_ends_with_a_reset() {
    let mut list = accesses(STOP);
    // Status byte 2 in the reply (`firmware_status`: 0x1f).
    let reply = list
        .iter()
        .rposition(|access| *access == Access(false, 0x10a1c4, 1))
        .unwrap();
    let word = list[..reply]
        .iter()
        .rposition(|access| *access == Access(false, 0x10a1c4, 1))
        .unwrap();
    list[word].2 = 0x201;
    let mask = list
        .iter()
        .position(|access| *access == Access(true, 0x10a014, 0x40));
    list.truncate(mask.unwrap());
    reset_follows(&mut used(), list, 0x1f);
}

#[test]
fn a_halted_falcon_ends_the_session() {
    let mut session = used();
    let mut player = Player::new(accesses(
        "r:10a008:50 r:10a018:3871 r:10a01c:10072 r:10a094:0",
    ));
    // The message interrupt comes first, with nothing in the queue.
    player.after.insert(0x10a4c8, 0x57bc);
    player.after.insert(0x10a4cc, 0x57bc);
    assert_eq!(session.service(&mut player), Err(INVALID_STATE));
    // The error stays.
    let mut player = Player::new(vec![]);
    assert_eq!(session.service(&mut player), Err(INVALID_STATE));
    assert!(player.extra.is_empty());
}

#[test]
fn a_program_that_never_stops_sending_does_not_keep_the_driver() {
    let mut session = ready();
    let mut player = Player::new(vec![]);
    player.after.extend([
        (0x10a008, 0x40),
        (0x10a018, 0x3871),
        (0x10a01c, 0x1_0072),
        (0x10a4c8, 0x57c4),
        (0x10a4cc, 0x57bc),
        // Each message is an event of unit 1 with 8 bytes, and the next one is there at once.
        (0x10a1c4, 0x801),
    ]);
    assert_eq!(session.service(&mut player), Ok(()));
    assert_eq!(session.0.other_events, MESSAGES_PER_PASS);
    assert_eq!(player.extra.last(), Some(&Access(true, 0x10a000, 0x40)));
}

#[test]
fn no_command_goes_out_before_the_first_message() {
    let mut player = Player::new(vec![]);
    let status = new().execute(&mut player, 1, &mut [0; 0x14]);
    assert_eq!(status, Err(INVALID_STATE));
    assert!(player.extra.is_empty());
}

#[test]
fn a_command_with_a_lost_bus_is_an_error() {
    let mut list = accesses(STOP);
    list.truncate(14);
    list.push(Access(false, 0x10a008, u32::MAX));
    let mut player = Player::new(list);
    player.after.insert(0, u32::MAX);
    let mut request = pmu_unload::detach_request();
    let sent = used().execute(&mut player, 0, &mut request);
    assert!(sent.is_err(), "{}", format!("{sent:?}") as String);
}
