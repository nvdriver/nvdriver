//! OpenGL's vertical blank objects (`disp_sw`) on the fixture of `channel_tests`.
use super::*;
use crate::fifo::sw_method::{Batch, Method};
use crate::rmapi::{disp_sw, slab};

const MEMORY: u32 = 0x5c00_0080;
/// The virtual memory of `SPACE` that programs map through.
const VIRTUAL: u32 = 0x5c00_0081;
const OBJECTS: [u32; 4] = [0x5c00_0090, 0x5c00_0091, 0x5c00_0092, 0x5c00_0093];
/// Where [`with_objects`] maps the second page of `MEMORY`.
const VA: u64 = 0x1_0412_0000;

fn head(head: u32) -> [u8; disp_sw::PARAMS] {
    let mut params = [0; disp_sw::PARAMS];
    put(&mut params, 0, head);
    params
}

/// A world with a display and channel `CH0`.
fn with_display() -> World {
    let mut world = World::new();
    let facts = world.node.gpus.facts_mut(GPU).unwrap();
    facts.display_fuse = Some(DisplayFuse { jtag: 0xa, fuse: 0 });
    world.engine.kernel.channel_blocks = 0b11;
    world.compute_group(TSG, SHARE);
    let params = ChannelParams::workload(0, NOTIFIER, SHARE);
    assert_eq!(world.channel(TSG, CH0, &params).0, 0);
    world
}

/// What OpenGL makes: an object per head, and memory that the GPU and the kernel see. Returns its pages.
fn with_objects(map_flags: u32) -> (World, OsToken) {
    let mut world = with_display();
    for (number, handle) in OBJECTS.into_iter().enumerate() {
        assert_eq!(
            world
                .alloc(CH0, handle, disp_sw::CLASS, &head(number as u32))
                .0,
            0
        );
    }
    assert_eq!(world.notifier(world.client, MEMORY, 0x3000), 0);
    let mut params = [0; 24];
    put(&mut params, 0, 0x400_0000);
    put(&mut params, 16, SPACE);
    assert_eq!(world.alloc(DEVICE, VIRTUAL, 0x70, &params).0, 0);
    let mut top = [0u8; 0x40];
    for (at, value) in [(0, world.client), (4, DEVICE), (8, VIRTUAL), (12, MEMORY)] {
        put(&mut top, at, value);
    }
    put(&mut top, 0x10, 0x1000);
    put(&mut top, 0x18, 0x2000);
    put(&mut top, 0x20, 0x8000 | map_flags);
    top[0x30..0x38].copy_from_slice(&VA.to_le_bytes());
    let who = world.who;
    let (result, top, _) = world.call(&who, 0x57, true, &top, &[], &mut []);
    let va = [word(&top, 0x30), word(&top, 0x34)];
    assert_eq!(
        (result, word(&top, 0x38), va),
        (0, 0, [VA as u32, (VA >> 32) as u32])
    );
    let memory = world
        .node
        .classes
        .memory
        .find(world.client, MEMORY)
        .unwrap();
    let Backing::System { pages, .. } = memory.backing else {
        panic!("{:?}", memory.backing);
    };
    (world, pages)
}

/// Runs methods of `CH0` on subchannel 5, each time with the events that were posted. True when the channel goes on.
fn run(world: &mut World, methods: &[(u16, u32)]) -> (bool, Vec<u32>) {
    let channel = world.id(CH0);
    let mut posted = vec![];
    let mut goes_on = true;
    for &(address, data) in methods {
        let method = Method {
            subchannel: 5,
            address,
            data,
        };
        let stopped = world.node.classes.run_sw_methods(
            &mut world.engine,
            &mut world.os,
            GPU,
            &Batch::of(channel, &[method]),
            &mut |_, event| posted.push(event.handle),
        );
        goes_on &= stopped.is_none();
    }
    (goes_on, posted)
}

fn class_engine_id(world: &mut World, object: u32) -> (u32, [u32; 4]) {
    let mut params = [0; 16];
    put(&mut params, 0, object);
    let (status, reply) = world.control(CH0, channel::CMD_CLASS_ENGINE_ID, &params);
    (status, [0, 4, 8, 12].map(|at| word(&reply, at)))
}

#[test]
fn objects_need_a_display_and_a_head_of_it_and_get_the_next_free_id() {
    let mut world = with_display();
    let class = disp_sw::CLASS;
    let facts = world.node.gpus.facts_mut(GPU).unwrap();
    facts.display_fuse = Some(DisplayFuse { jtag: 0xa, fuse: 1 });
    assert_eq!(world.alloc(CH0, OBJECTS[0], class, &head(0)).0, 0x1f);
    let facts = world.node.gpus.facts_mut(GPU).unwrap();
    facts.display_fuse = Some(DisplayFuse { jtag: 0xa, fuse: 0 });
    assert_eq!(world.alloc(CH0, OBJECTS[0], class, &head(4)).0, 0x1a);
    for (number, handle) in (0..).zip(OBJECTS) {
        assert_eq!(world.alloc(CH0, handle, class, &head(number)).0, 0);
        // As a GTX 1070 with the stock driver answers [O].
        let reply = [handle, number + 1, 0x9072, 0x22];
        assert_eq!(class_engine_id(&mut world, handle), (0, reply));
    }
    assert_eq!(world.free(OBJECTS[1]), 0);
    assert_eq!(
        class_engine_id(&mut world, OBJECTS[1]).0,
        status::OBJECT_NOT_FOUND.0
    );
    assert_eq!(world.alloc(CH0, OBJECTS[1], class, &head(1)).0, 0);
    assert_eq!(class_engine_id(&mut world, OBJECTS[1]).1[1], 5);
    // An insert that fails leaves no object behind.
    assert_eq!(world.free(OBJECTS[3]), 0);
    world.node.classes.fail_entry_insert = true;
    assert_eq!(world.alloc(CH0, OBJECTS[3], class, &head(3)).0, 0x1a);
    assert_eq!(
        class_engine_id(&mut world, OBJECTS[3]).0,
        status::OBJECT_NOT_FOUND.0
    );
    // Around the end of the 16 bits: not 0, and none that is in use.
    let (mut table, mut last_id) = (disp_sw::Table::<slab::DefaultAlloc>::new(), 0xfffe);
    for expected in [0xffff, 1, 2] {
        assert!(table.add(1, expected.into(), 3, &mut last_id));
        assert_eq!(last_id, expected);
    }
    last_id = 0xfffe;
    assert!(table.add(1, 9, 3, &mut last_id));
    assert_eq!(last_id, 3);
}

#[test]
fn a_notification_is_written_and_its_event_posted() {
    let (mut world, pages) = with_objects(0x20);
    let client = world.client;
    let who = world.who;
    let os = os_event(client, 0x24);
    world.call(&who, event::ESC_ALLOC_OS_EVENT, false, &os, &[], &mut []);
    // One event for each notification index of the second object, one on the first.
    let events = [
        (0x5c00_00a0, OBJECTS[1], 9),
        (0x5c00_00a1, OBJECTS[1], 8),
        (0x5c00_00a2, OBJECTS[0], 9),
    ];
    for (handle, source, index) in events {
        let params = event_params(client, index, 0x24);
        assert_eq!(world.alloc(source, handle, 0x79, &params).0, 0);
    }
    // The second object by its ID; its notifier array is at VA + 0x1160 of the mapping.
    let notifier = [(0, 2), (0x104, 1), (0x108, 0x0412_1160)];
    assert_eq!(run(&mut world, &notifier), (true, vec![]));
    assert!(world.os.stored.is_empty());
    assert_eq!(run(&mut world, &[(0x10c, 1)]), (true, vec![0x5c00_00a0]));
    // Record 9: time (low word first), info32, info16, status.
    let record = 0x1000 + 0x1160 + 9 * 16;
    let [high, low] = world.engine.timestamp(GPU);
    let stored = &world.os.stored;
    assert_eq!(stored[&(pages, record)], low.to_le_bytes());
    assert_eq!(stored[&(pages, record + 4)], high.to_le_bytes());
    assert_eq!(stored[&(pages, record + 8)], [0; 4]);
    assert_eq!(stored[&(pages, record + 12)], [0; 2]);
    assert_eq!(stored[&(pages, record + 14)], [0; 2]);
    assert_eq!(stored.len(), 5);
    // Without the request for events, and without a notifier.
    assert_eq!(run(&mut world, &[(0x10c, 0)]), (true, vec![]));
    world.os.stored.clear();
    let first = [(0, 1), (0x100, 7), (0x10c, 1)];
    assert_eq!(run(&mut world, &first), (true, vec![0x5c00_00a2]));
    // A notifier that is not mapped does not keep the event back.
    let unmapped = [(0x104, 0), (0x108, 0x1000), (0x10c, 1)];
    assert_eq!(run(&mut world, &unmapped), (true, vec![0x5c00_00a2]));
    assert!(world.os.stored.is_empty());
}

#[test]
fn a_semaphore_is_released_with_the_time() {
    let (mut world, pages) = with_objects(0x20);
    let release = [
        (0, disp_sw::CLASS),
        (0x1b00, 1),
        (0x1b04, 0x0412_1ff0),
        (0x1b08, 0x1234_5678),
        (0x1b10, 2),
        (0x1b0c, 0),
    ];
    assert_eq!(run(&mut world, &release), (true, vec![]));
    let [high, low] = world.engine.timestamp(GPU);
    let at = 0x1000 + 0x1ff0;
    let stored = &world.os.stored;
    assert_eq!(stored[&(pages, at)], 0x1234_5678u32.to_le_bytes());
    assert_eq!(stored[&(pages, at + 8)], low.to_le_bytes());
    assert_eq!(stored[&(pages, at + 12)], high.to_le_bytes());
    assert_eq!(stored.len(), 3);
    // The whole record has to be in the mapping, and the high half comes first.
    assert!(!run(&mut world, &[(0x1b04, 0x0412_1ff4)]).0);
    assert!(run(&mut world, &[(0x1b00, 1)]).0);
    assert!(!run(&mut world, &[(0x1b04, 0x0412_1ff4)]).0);
    // After an unmap of the first page the second is still there.
    let mut top = [0u8; 0x30];
    for (at, value) in [(0, world.client), (4, DEVICE), (8, VIRTUAL), (12, MEMORY)] {
        put(&mut top, at, value);
    }
    top[0x18..0x20].copy_from_slice(&VA.to_le_bytes());
    top[0x20..0x28].copy_from_slice(&0x1000u64.to_le_bytes());
    world.os.stored.clear();
    let who = world.who;
    let (result, top, _) = world.call(&who, 0x58, true, &top, &[], &mut []);
    assert_eq!((result, word(&top, 0x28)), (0, 0));
    let again = [(0x1b00, 1), (0x1b04, 0x0412_1ff0), (0x1b0c, 0)];
    assert_eq!(run(&mut world, &again), (true, vec![]));
    assert_eq!(world.os.stored[&(pages, at)], 0x1234_5678u32.to_le_bytes());
}

#[test]
fn a_method_that_stock_refuses_stops_the_channel() {
    let (mut world, _) = with_objects(0x20);
    // Nothing is bound to the subchannel yet, and no object has this name.
    assert!(!run(&mut world, &[(0x100, 0)]).0);
    assert!(!run(&mut world, &[(0, 5)]).0);
    assert!(run(&mut world, &[(0, 0)]).0);
    let refused = [
        (0x104, 0x100),
        (0x108, 2),
        (0x110, 0),
        (0x1b00, 0x100),
        (0x1b04, 0x0412_0000),
        (0x1b14, 0),
    ];
    for method in refused {
        assert!(!run(&mut world, &[method]).0, "{method:x?}");
    }
    // A release without an address never ends, and the semaphore methods are refused from then on.
    assert!(run(&mut world, &[(0x1b0c, 0), (0x10c, 0)]).0);
    for method in [(0x1b00, 0), (0x1b08, 0), (0x1b10, 0)] {
        assert!(!run(&mut world, &[method]).0, "{method:x?}");
    }
    // The instance block of the channel to stop; a batch without a channel stops none.
    let instance = world
        .node
        .classes
        .channels
        .channel(world.client, CH0)
        .unwrap()
        .instance;
    let bad = Method {
        subchannel: 7,
        address: 0x100,
        data: 0,
    };
    for (channel, stopped) in [(world.id(CH0), Some(instance.address)), (77, None)] {
        let batch = Batch::of(channel, &[bad]);
        let (engine, os) = (&mut world.engine, &mut world.os);
        let ran = world
            .node
            .classes
            .run_sw_methods(engine, os, GPU, &batch, &mut |_, _| ());
        assert_eq!(ran, stopped);
    }
}

/// Stock only logs an assertion for memory that the client did not map for the kernel.
#[test]
fn memory_without_a_kernel_mapping_is_not_written() {
    let (mut world, _) = with_objects(0);
    let release = [(0, 0), (0x1b00, 1), (0x1b04, 0x0412_0000), (0x1b0c, 0)];
    assert_eq!(run(&mut world, &release), (true, vec![]));
    assert!(world.os.stored.is_empty());
}
