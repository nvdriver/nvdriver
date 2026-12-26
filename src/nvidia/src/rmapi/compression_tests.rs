//! Compressed video memory of a GTX 1070 (`gpu::cbc_compbit`, `mmu::pascal_kinds`) through the RM API.
use super::*;

/// A request for memory: surface type, `NVOS32_ALLOC_FLAGS`, attr, attr2 and size. Then what the reply has: attr, attr2,
/// PTE kind and size.
type Request = (u32, u32, u32, u32, u64, u32, u32, u32, u64);

/// Every different request with compression that OpenGL and Vulkan programs made on a GTX 1070 with the closed 580.178.04
/// driver, and its reply (recorded with `tools/ioctl_capture`).
#[rustfmt::skip]
const RECORDED: [Request; 77] = [
    (0, 0x0000c000, 0x00022004, 4, 0x3f0000, 0x11821004, 0x00100006, 0xdb, 0x400000),
    (0, 0x0000c000, 0x00022005, 4, 0x7d0000, 0x11821005, 0x00100006, 0xe9, 0x800000),
    (0, 0x0000c000, 0x00022006, 4, 0xfa0000, 0x11821006, 0x00100006, 0xf5, 0x1000000),
    (1, 0x0000c000, 0x003a2002, 4, 0x200000, 0x11ba1002, 0x00100006, 0x36, 0x200000),
    (1, 0x0000c000, 0x00222004, 4, 0x3f0000, 0x11a21004, 0x00100006, 0x17, 0x400000),
    (1, 0x0000c000, 0x000a2004, 4, 0x3f0000, 0x118a1004, 0x00100006, 0x17, 0x400000),
    (1, 0x0000c000, 0x00162004, 4, 0x3f0000, 0x11961004, 0x00100006, 0x86, 0x400000),
    (1, 0x0000c000, 0x002e2005, 4, 0x7d0000, 0x11ae1005, 0x00100006, 0xce, 0x800000),
    (1, 0x0000c000, 0x00022001, 4, 0x100000, 0x11021001, 0x00000005, 0x2b, 0x100000),
    (0, 0x0000c000, 0x00022014, 4, 0x7d0000, 0x11821014, 0x00100006, 0xcc, 0x800000),
    (0, 0x0000c000, 0x00022015, 4, 0xfa0000, 0x11821015, 0x00100006, 0xcd, 0x1000000),
    (0, 0x0000c000, 0x00022016, 4, 0x1f40000, 0x11821016, 0x00100006, 0xf7, 0x2000000),
    (1, 0x0000c000, 0x003a2012, 4, 0x3f0000, 0x11ba1012, 0x00100006, 0x37, 0x400000),
    (1, 0x0000c000, 0x00222014, 4, 0x7d0000, 0x11a21014, 0x00100006, 0x18, 0x800000),
    (1, 0x0000c000, 0x000a2014, 4, 0x7d0000, 0x118a1014, 0x00100006, 0x18, 0x800000),
    (1, 0x0000c000, 0x00162014, 4, 0x7d0000, 0x11961014, 0x00100006, 0x87, 0x800000),
    (1, 0x0000c000, 0x002e2015, 4, 0xfa0000, 0x11ae1015, 0x00100006, 0xcf, 0x1000000),
    (1, 0x0000c000, 0x00022011, 4, 0x200000, 0x11821011, 0x00100005, 0x2b, 0x200000),
    (0, 0x0000c000, 0x00022034, 4, 0xfa0000, 0x11821034, 0x00100006, 0x2c, 0x1000000),
    (0, 0x0000c000, 0x00022035, 4, 0x1f40000, 0x11821035, 0x00100006, 0x2d, 0x2000000),
    (0, 0x0000c000, 0x00022036, 4, 0x3e80000, 0x11821036, 0x00100006, 0xf9, 0x4000000),
    (1, 0x0000c000, 0x003a2032, 4, 0x7e0000, 0x11ba1032, 0x00100006, 0x38, 0x800000),
    (1, 0x0000c000, 0x00222034, 4, 0xfa0000, 0x11a21034, 0x00100006, 0x19, 0x1000000),
    (1, 0x0000c000, 0x000a2034, 4, 0xfa0000, 0x118a1034, 0x00100006, 0x19, 0x1000000),
    (1, 0x0000c000, 0x00162034, 4, 0xfa0000, 0x11961034, 0x00100006, 0x88, 0x1000000),
    (1, 0x0000c000, 0x002e2035, 4, 0x1f40000, 0x11ae1035, 0x00100006, 0xd0, 0x2000000),
    (1, 0x0000c000, 0x00022031, 4, 0x400000, 0x11821031, 0x00100005, 0x2b, 0x400000),
    (0, 0x0000c000, 0x00022054, 4, 0x1f40000, 0x11821054, 0x00100006, 0xe5, 0x2000000),
    (0, 0x0000c000, 0x00022055, 4, 0x3e80000, 0x11821055, 0x00100006, 0xf3, 0x4000000),
    (0, 0x0000c000, 0x00022056, 4, 0x7d00000, 0x11821056, 0x00100006, 0xfb, 0x7e00000),
    (1, 0x0000c000, 0x003a2052, 4, 0xfa0000, 0x11ba1052, 0x00100006, 0x39, 0x1000000),
    (1, 0x0000c000, 0x00222054, 4, 0x1f40000, 0x11a21054, 0x00100006, 0x1a, 0x2000000),
    (1, 0x0000c000, 0x000a2054, 4, 0x1f40000, 0x118a1054, 0x00100006, 0x1a, 0x2000000),
    (1, 0x0000c000, 0x00162054, 4, 0x1f40000, 0x11961054, 0x00100006, 0x89, 0x2000000),
    (1, 0x0000c000, 0x002e2055, 4, 0x3e80000, 0x11ae1055, 0x00100006, 0xd1, 0x4000000),
    (1, 0x0000c000, 0x00022051, 4, 0x7e0000, 0x11821051, 0x00100005, 0x2b, 0x800000),
    (0, 0x0000c000, 0x00022004, 4, 0x72000, 0x11021004, 0x00000006, 0xdb, 0x80000),
    (0, 0x0000c000, 0x00022005, 4, 0xe4000, 0x11021005, 0x00000006, 0xe9, 0xf0000),
    (0, 0x0000c000, 0x00022006, 4, 0x1c2000, 0x11021006, 0x00000006, 0xf5, 0x1d0000),
    (1, 0x0000c000, 0x003a2002, 4, 0x3c000, 0x113a1002, 0x00000006, 0x36, 0x40000),
    (1, 0x0000c000, 0x00222004, 4, 0x72000, 0x11221004, 0x00000006, 0x17, 0x80000),
    (1, 0x0000c000, 0x000a2004, 4, 0x72000, 0x110a1004, 0x00000006, 0x17, 0x80000),
    (1, 0x0000c000, 0x00162004, 4, 0x72000, 0x11161004, 0x00000006, 0x86, 0x80000),
    (1, 0x0000c000, 0x002e2005, 4, 0xe4000, 0x112e1005, 0x00000006, 0xce, 0xf0000),
    (0, 0x0000c000, 0x00022014, 4, 0xe4000, 0x11021014, 0x00000006, 0xcc, 0xf0000),
    (0, 0x0000c000, 0x00022015, 4, 0x1c2000, 0x11021015, 0x00000006, 0xcd, 0x1d0000),
    (1, 0x0000c000, 0x003a2012, 4, 0x72000, 0x113a1012, 0x00000006, 0x37, 0x80000),
    (1, 0x0000c000, 0x00222014, 4, 0xe4000, 0x11221014, 0x00000006, 0x18, 0xf0000),
    (1, 0x0000c000, 0x000a2014, 4, 0xe4000, 0x110a1014, 0x00000006, 0x18, 0xf0000),
    (1, 0x0000c000, 0x00162014, 4, 0xe4000, 0x11161014, 0x00000006, 0x87, 0xf0000),
    (1, 0x0000c000, 0x002e2015, 4, 0x1c2000, 0x112e1015, 0x00000006, 0xcf, 0x1d0000),
    (1, 0x0000c000, 0x00022011, 4, 0x3c000, 0x11021011, 0x00000005, 0x2b, 0x40000),
    (0, 0x0000c000, 0x00022034, 4, 0x17c000, 0x11021034, 0x00000006, 0x2c, 0x180000),
    (1, 0x0000c000, 0x003a2032, 4, 0xbe000, 0x113a1032, 0x00000006, 0x38, 0xc0000),
    (1, 0x0000c000, 0x00222034, 4, 0x17c000, 0x11221034, 0x00000006, 0x19, 0x180000),
    (1, 0x0000c000, 0x000a2034, 4, 0x17c000, 0x110a1034, 0x00000006, 0x19, 0x180000),
    (1, 0x0000c000, 0x00162034, 4, 0x17c000, 0x11161034, 0x00000006, 0x88, 0x180000),
    (1, 0x0000c000, 0x00022031, 4, 0x64000, 0x11021031, 0x00000005, 0x2b, 0x70000),
    (1, 0x0000c000, 0x003a2052, 4, 0x17c000, 0x113a1052, 0x00000006, 0x39, 0x180000),
    (1, 0x0000c000, 0x00022051, 4, 0xbe000, 0x11021051, 0x00000005, 0x2b, 0xc0000),
    (0, 0x0000c000, 0x00022016, 4, 0x1e000, 0x11021016, 0x00000006, 0xf7, 0x20000),
    (0, 0x0000c000, 0x00022035, 4, 0x1e000, 0x11021035, 0x00000006, 0x2d, 0x20000),
    (0, 0x0000c000, 0x00022036, 4, 0x3c000, 0x11021036, 0x00000006, 0xf9, 0x40000),
    (1, 0x0000c000, 0x002e2035, 4, 0x1e000, 0x112e1035, 0x00000006, 0xd0, 0x20000),
    (0, 0x0000c000, 0x00022054, 4, 0x1e000, 0x11021054, 0x00000006, 0xe5, 0x20000),
    (0, 0x0000c000, 0x00022055, 4, 0x3c000, 0x11021055, 0x00000006, 0xf3, 0x40000),
    (0, 0x0000c000, 0x00022056, 4, 0x78000, 0x11021056, 0x00000006, 0xfb, 0x80000),
    (1, 0x0000c000, 0x00222054, 4, 0x1e000, 0x11221054, 0x00000006, 0x1a, 0x20000),
    (1, 0x0000c000, 0x000a2054, 4, 0x1e000, 0x110a1054, 0x00000006, 0x1a, 0x20000),
    (1, 0x0000c000, 0x00162054, 4, 0x1e000, 0x11161054, 0x00000006, 0x89, 0x20000),
    (1, 0x0000c000, 0x002e2055, 4, 0x3c000, 0x112e1055, 0x00000006, 0xd1, 0x40000),
    (2, 0x040ac10d, 0x01022004, 4, 0x10000, 0x17022004, 0x00000005, 0xdb, 0x10000),
    (1, 0x040ac10d, 0x010a2004, 4, 0x10000, 0x170a2004, 0x00000005, 0x17, 0x10000),
    (2, 0x0000c00d, 0x00022004, 4, 0x200000, 0x11821004, 0x00100006, 0xdb, 0x200000),
    (0, 0x000a0000, 0x11821004, 1048582, 0x200000, 0x17821004, 0x00100005, 0xdb, 0x200000),
    (2, 0x0000c00d, 0x00022004, 4, 0x100000, 0x11021004, 0x00000006, 0xdb, 0x100000),
    (0, 0x000a0000, 0x11021004, 6, 0x100000, 0x17021004, 0x00000005, 0xdb, 0x100000),
];

const COLOUR: u32 = 0x5d00_0001;
const OTHER: u32 = 0x5d00_0002;
/// What a program maps memory with.
const VIRTUAL: u32 = 0x5d00_0003;

/// A device of a GTX 1070 that has `lines` tag lines, `None` without compression.
fn gtx_1070(lines: Option<u32>) -> World {
    let mut world = World::bare();
    let mut facts = GpuFacts::new(0x1340_00a1, 0x1b81_10de, 0x3703_1458, 0xa1);
    facts.video = Some(VideoRegion {
        base: 0,
        last: 0x1_dfff_ffff,
    });
    facts.tag_lines = lines.is_some();
    world.node.gpus.set_facts(GPU, facts).unwrap();
    world.engine.tags = lines.map(TagLines::new);
    let mut device = [0u8; 56];
    put(&mut device, 4, world.client);
    device[48] = 1;
    assert_eq!(world.alloc(world.client, DEVICE, 0x80, &device).0, 0);
    world
}

/// The status, attr, attr2, PTE kind and size of the reply.
fn request(
    world: &mut World,
    handle: u32,
    (surface, flags, attr, attr2, size, ..): Request,
) -> (u32, u32, u32, u32, u64) {
    let mut params = [0u8; memory::PARAMS];
    let words = [
        (0, world.client),
        (4, surface),
        (8, flags),
        (24, attr),
        (28, attr2),
    ];
    for (offset, value) in words {
        put(&mut params, offset, value);
    }
    params[64..72].copy_from_slice(&size.to_le_bytes());
    if flags & memory::FLAG_ALIGNMENT_FORCE != 0 {
        params[72..80].copy_from_slice(&0x1_0000u64.to_le_bytes());
    }
    let class = if flags & memory::FLAG_VIRTUAL != 0 {
        memory::CLASS_VIRTUAL
    } else {
        memory::CLASS_VIDEO
    };
    let (status, reply) = world.alloc(DEVICE, handle, class, &params);
    let size = u64::from_le_bytes(reply[64..72].try_into().unwrap());
    let [attr, attr2, kind] = [24, 28, 32].map(|offset| word(&reply, offset));
    (status, attr, attr2, kind, size)
}

/// The kind that the memory object has.
fn object_kind(world: &World, handle: u32) -> u8 {
    match world.node.classes.memory.find(world.client, handle) {
        Some(memory::Object {
            backing: Backing::Video { pte_kind, .. },
            ..
        }) => pte_kind,
        other => panic!("{other:?}"),
    }
}

/// `NV_ESC_RM_MAP_MEMORY` of the first page.
fn cpu_map(world: &mut World, handle: u32) -> u32 {
    let mut map = [0u8; 0x38];
    for (offset, value) in [
        (0, world.client),
        (4, DEVICE),
        (8, handle),
        (24, 0x1000),
        (48, 17),
    ] {
        put(&mut map, offset, value);
    }
    let who = world.who;
    let (result, reply, _) = world.call(&who, escape::RM_MAP_MEMORY, true, &map, &[], &mut []);
    assert_eq!(result, 0);
    word(&reply, 40)
}

/// 1 MiB of a surface with 32 bits per sample.
const fn colour(compression: u32) -> Request {
    let attr = 0x0002_0004 | compression << 12;
    (0, 0xc000, attr, 4, 0x10_0000, 0, 0, 0, 0)
}
const NONE: u32 = 0;
const REQUIRED: u32 = 1;
const ANY: u32 = 2;

#[test]
fn replies_are_those_of_the_closed_driver() {
    let mut world = gtx_1070(Some(0x2_0000));
    for recorded in RECORDED {
        let reply = request(&mut world, COLOUR, recorded);
        let (.., attr, attr2, kind, size) = recorded;
        assert_eq!(reply, (0, attr, attr2, kind, size), "{recorded:x?}");
        if recorded.1 & memory::FLAG_VIRTUAL == 0 {
            assert_eq!(u32::from(object_kind(&world, COLOUR)), kind);
        }
        assert_eq!(world.free(COLOUR), 0);
    }
}

#[test]
fn a_surface_without_tag_lines_is_not_compressed() {
    // 16 lines of 17: line 0 is never used.
    let mut world = gtx_1070(Some(17));
    let compressed = (0, 0x1102_1004, 6, 0xdb, 0x10_0000);
    assert_eq!(request(&mut world, COLOUR, colour(ANY)), compressed);
    // As in the closed driver the reply keeps the kind, and COMPR says NONE.
    let refused = request(&mut world, OTHER, colour(ANY));
    assert_eq!(refused, (0, 0x1102_0004, 6, 0xdb, 0x10_0000));
    assert_eq!(object_kind(&world, OTHER), 0xfe);
    assert_eq!(world.free(OTHER), 0);

    let used = |world: &mut World| world.node.classes.memory.video_allocated_bytes(GPU);
    let before = used(&mut world);
    let refused = request(&mut world, OTHER, colour(REQUIRED));
    assert_eq!(refused.0, status::INSUFFICIENT_RESOURCES.0);
    assert_eq!(used(&mut world), before);
    // The lines of freed memory are free.
    assert_eq!(world.free(COLOUR), 0);
    assert_eq!(request(&mut world, OTHER, colour(REQUIRED)), compressed);
}

#[test]
fn requests_that_cannot_be_compressed() {
    let mut world = gtx_1070(Some(0x100));
    let with = |attr: u32, request: Request| {
        (
            request.0,
            request.1,
            request.2 | attr,
            4,
            0x1_0000,
            0,
            0,
            0,
            0,
        )
    };
    const SMALL_PAGES: u32 = 1 << 23;
    const COVERAGE_PROVIDED: u32 = 8;
    let refused = |world: &mut World, wanted: Request| request(world, COLOUR, wanted).0;
    assert_eq!(
        refused(&mut world, with(SMALL_PAGES, colour(REQUIRED))),
        0x56
    );
    assert_eq!(
        refused(&mut world, with(COVERAGE_PROVIDED, colour(REQUIRED))),
        0x1a
    );
    assert_eq!(refused(&mut world, colour(3)), 0x1f);

    let small = request(&mut world, COLOUR, with(SMALL_PAGES, colour(ANY)));
    assert_eq!(small, (0, 0x1082_2004, 6, 0xdb, 0x1_0000));
    let covered = request(&mut world, OTHER, with(COVERAGE_PROVIDED, colour(ANY)));
    assert_eq!(covered, (0, 0x1102_000c, 6, 0xdb, 0x1_0000));
    for handle in [COLOUR, OTHER] {
        assert_eq!(object_kind(&world, handle), 0xfe);
        assert_eq!(world.free(handle), 0);
    }
    // 8 bits per sample have no compressed kind.
    let (_, flags, _, attr2, size, ..) = colour(ANY);
    let bytes = (0, flags, 0x0002_2001, attr2, size, 0, 0, 0, 0);
    assert_eq!(
        request(&mut world, COLOUR, bytes),
        (0, 0x1102_0001, 5, 0xfe, 0x10_0000)
    );
}

/// A CPU map would show the compressed blocks as they are (SD-285).
#[test]
fn only_memory_without_compression_has_a_cpu_map() {
    let mut world = gtx_1070(Some(0x100));
    assert_eq!(request(&mut world, COLOUR, colour(REQUIRED)).0, 0);
    assert_eq!(cpu_map(&mut world, COLOUR), status::NOT_SUPPORTED.0);
    assert_eq!(request(&mut world, OTHER, colour(NONE)).0, 0);
    assert_eq!(cpu_map(&mut world, OTHER), 0);
}

#[test]
fn a_gpu_without_a_tag_store_compresses_nothing() {
    let mut world = gtx_1070(None);
    for compression in [NONE, REQUIRED, ANY] {
        let reply = request(&mut world, COLOUR, colour(compression));
        assert_eq!(reply, (0, 0x1102_0004, 5, 0xfe, 0x10_0000));
        assert_eq!(cpu_map(&mut world, COLOUR), 0);
        assert_eq!(world.free(COLOUR), 0);
    }
}

/// `NV_ESC_RM_MAP_MEMORY_DMA`: the status and the address.
fn gpu_map(world: &mut World, handle: u32, offset: u64, bytes: u64, at: Option<u64>) -> (u32, u64) {
    let mut map = [0u8; 0x40];
    let flags = u32::from(at.is_some()) << 15; // NVOS46_FLAGS_DMA_OFFSET_FIXED
    for (at, value) in [
        (0, world.client),
        (4, DEVICE),
        (8, VIRTUAL),
        (12, handle),
        (32, flags),
    ] {
        put(&mut map, at, value);
    }
    for (at, value) in [(16, offset), (24, bytes), (48, at.unwrap_or(0))] {
        map[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    let who = world.who;
    let (result, map, _) = world.call(&who, 0x57, true, &map, &[], &mut []);
    assert_eq!(result, 0);
    let va = u64::from_le_bytes(map[48..56].try_into().unwrap());
    (word(&map, 56), va)
}

/// `NV_ESC_RM_UNMAP_MEMORY_DMA` of `bytes` (0: the whole map).
fn gpu_unmap(world: &mut World, handle: u32, va: u64, bytes: u64) -> u32 {
    let mut unmap = [0u8; 0x30];
    for (at, value) in [(0, world.client), (4, DEVICE), (8, VIRTUAL), (12, handle)] {
        put(&mut unmap, at, value);
    }
    for (at, value) in [(24, va), (32, bytes)] {
        unmap[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    let who = world.who;
    let (result, unmap, _) = world.call(&who, 0x58, true, &unmap, &[], &mut []);
    assert_eq!(result, 0);
    word(&unmap, 40)
}

/// The image of a window of 300x300 pixels has 0x72000 bytes, and the program that shows it maps just those. A page
/// of 64 KiB has one tag line, so the map takes all of the last page, as with the closed driver.
#[test]
fn a_gpu_map_of_compressed_memory_is_made_of_whole_pages() {
    const IMAGE: u64 = 0x7_2000;
    let mut world = gtx_1070(Some(0x100));
    assert_eq!(world.alloc(DEVICE, VIRTUAL, 0x70, &[0; 24]).0, 0);
    let (surface, flags, attr, attr2, ..) = colour(REQUIRED);
    let image = (surface, flags, attr, attr2, IMAGE, 0, 0, 0, 0);
    assert_eq!(request(&mut world, COLOUR, image).0, 0);
    world.engine.take();
    let mapped = |world: &mut World, offset, bytes, at| {
        let reply = gpu_map(world, COLOUR, offset, bytes, at);
        (reply, world.engine.take())
    };
    let unmapped = |world: &mut World, va, bytes| {
        let status = gpu_unmap(world, COLOUR, va, bytes);
        (status, world.engine.take())
    };

    let ((status, whole), log) = mapped(&mut world, 0, IMAGE, None);
    assert_eq!((status, whole & 0xffff), (0, 0));
    assert_eq!(log, [format!("map-default-vram {whole:x} 0 80000 kind=db")]);
    // The address keeps the place in the page.
    let next = whole + 0x8_0000;
    let part = (
        (0, next + 0x2000),
        vec![format!("map-default-vram {next:x} 10000 10000 kind=db")],
    );
    assert_eq!(mapped(&mut world, 0x1_2000, 0x1000, None), part);

    // An unmap takes the same pages, and they are free then.
    for bytes in [0, 0x1000] {
        let gone = (0, vec![format!("unmap-default-vram {next:x} 10000")]);
        assert_eq!(unmapped(&mut world, next + 0x2000, bytes), gone);
        assert_eq!(unmapped(&mut world, next + 0x2000, bytes), (0x57, vec![]));
        assert_eq!(mapped(&mut world, 0x1_2000, 0x1000, None), part);
    }
    let gone = (0, vec![format!("unmap-default-vram {whole:x} 80000")]);
    assert_eq!(unmapped(&mut world, whole, IMAGE), gone);

    // A program that asks for an address has to ask for the same place in the page.
    let wrong = mapped(&mut world, 0x1_2000, 0x1000, Some(whole + 0x1000));
    assert_eq!((wrong.0 .0, wrong.1), (0x1f, vec![]));
    for asked in [whole, whole + 0x2000] {
        let ((status, va), log) = mapped(&mut world, 0x1_2000, 0x1000, Some(asked));
        assert_eq!((status, va), (0, whole + 0x2000));
        assert_eq!(
            log,
            [format!("map-default-vram {whole:x} 10000 10000 kind=db")]
        );
        assert_eq!(unmapped(&mut world, va, 0).0, 0);
    }
}

/// Other memory is mapped in steps of 4 KiB.
#[test]
fn a_gpu_map_without_compression_has_the_length_asked_for() {
    let mut world = gtx_1070(Some(0x100));
    assert_eq!(world.alloc(DEVICE, VIRTUAL, 0x70, &[0; 24]).0, 0);
    assert_eq!(request(&mut world, OTHER, colour(NONE)).0, 0);
    world.engine.take();
    let (status, va) = gpu_map(&mut world, OTHER, 0x1_2000, 0x3800, None);
    assert_eq!((status, va & 0xffff), (0, 0));
    assert_eq!(gpu_unmap(&mut world, OTHER, va, 0x3800), 0);
    assert_eq!(
        world.engine.take(),
        [
            format!("map-default-vram {va:x} 12000 4000 kind=fe"),
            format!("unmap-default-vram {va:x} 4000"),
        ]
    );
}
