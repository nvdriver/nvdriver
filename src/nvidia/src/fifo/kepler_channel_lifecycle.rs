//! Kepler GK10x FIFO channel memory and lifecycle methods (offline model).
//!
//! This module reproduces six NVIDIA 470.256.02 HAL bodies that the Kepler
//! scheduler owns: `fifoChannelAllocMem_GK104`, `fifoChannelDestroyMem_GK104`,
//! `fifoReleaseChannel_GK104`, `fifoChannelHwStateAlloc_GK104`,
//! `fifoSetChannelInUse_GK104` and `fifoUnparkChannelFromEngine_GK104`.
//! It models their object-state fields, control flow, loops, error codes and
//! failure / release ordering without MMIO, kernel pointers or `unsafe`.
//! Nothing here runs on hardware or changes the 580/GV100 paths; Kepler first
//! open stays `-EOPNOTSUPP`.
//!
//! # Provenance and clean-room parity (`[A]`, `[D]`, `[E]`)
//!
//! Oracle: `NVIDIA-Linux-x86_64-470.256.02.run` -> `nv-kernel.o_binary`
//! - object SHA-256 `f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43`
//! - installer archive SHA-256 `d6451862deb695bb0447f3b7cd6268f73e81168c10e2c10597ff3fa01349b1de`
//!
//! Every address below is an ELF `st_value` read with `LC_ALL=C readelf -sW`.
//! Craft Anything (target `t_f1a669292097`, builtin engine) was used only for
//! address/raw-byte evidence and strings, never as a source of complete logic:
//! `native_function_study` / `native_function_pseudocode` truncate at the
//! relocatable `call` placeholders of this unlinked `.o_binary`.
//!
//! | method | symbol | `st_value` | size | installer | slot |
//! |---|---|---:|---:|---|---:|
//! | `fifoChannelAllocMem_GK104` | `_nv020206rm` | `0x3cbbe0` | 1799 B | `_nv003106rm` | `0x538` |
//! | `fifoChannelDestroyMem_GK104` | `_nv020216rm` | `0x3cc310` | 692 B | `_nv003106rm` | `0x540` |
//! | `fifoReleaseChannel_GK104` | `_nv020715rm` | `0x3cc790` | 684 B | `_nv003106rm` | `0x548` |
//! | `fifoChannelHwStateAlloc_GK104` | `_nv020256rm` | `0x3cb9c0` | 446 B | `_nv003107rm` | `0x8c0` |
//! | `fifoSetChannelInUse_GK104` | `_nv020862rm` | `0x3c8fd0` | 492 B | `_nv003107rm` | `0x958` |
//! | `fifoUnparkChannelFromEngine_GK104` | `_nv020918rm` | `0x3d0c30` | 776 B | `_nv003107rm` | `0x758` |
//!
//! Craft Anything evidence for the raw byte checks (`native_bytes_show`
//! coverage `complete`, returned length equals the symbol size; every byte was
//! compared against the small-window `objdump -dr -M intel` listing below):
//! - `_nv020206rm`: `ev_dd2e846684c01567a3d1702966ef7b852309239427241cb73dc1f08ad90035e4`
//! - `_nv020216rm`: `ev_ecdbfd3c42a821a09331b94213d689689c7f87db313c7d1f9629ad3e37a103f9`
//! - `_nv020715rm`: `ev_1332ab621dc472a8b9e467baeaf923d5d5077bd5f070e987c3e92e0a7e1197a4`
//! - `_nv020256rm`: `ev_93131436e3ac41f61ad820e70ef704e5b9c8c056c981c2a2901c75e64ea76a5b`
//! - `_nv020862rm`: `ev_fc66ff9514100f7817930b48a49480371bbd0530dafc70182fcf83f4e41c7883`
//! - `_nv020918rm`: `ev_754ec0e26657fbc5ee0c7bee5f9820e77ce3f62bf96c0779a6cfe67c7e1846ef`
//!
//! `native_function_address_show` confirmed the same six addresses:
//! `ev_365248e65f72ced43634ae40f91718bf2c58951ebc2b0a2b832b16ca1ccd9af2`,
//! `ev_2973f987a3f505884b897a0d1ce4efd0eb85e13a64a54a0df0f369c1cf9d84ed`,
//! `ev_e8c82c0138e69791a2654f64e50059b7550d73f5b3168c7e07e3f0bc9071d399`,
//! `ev_2f6cbb849fc5ab492863e9b2a7171fb29ea51550f9624b710a12264d2de9f734`,
//! `ev_70530b0bd6950bf6d4e6562b277829d001d383f60552242e3c919376b10fbfba`,
//! `ev_6314a1e7820c2c24bc1dc17e750a5b8a591d5bfcca3f1753cdc8c846026b4cd1`.
//! Raw-byte hex from each `native_bytes_show` was compared byte-for-byte with
//! the corresponding `objdump -dr` window (including the `R_X86_64_*`
//! relocations); no `builtin` lifter output was translated.
//!
//! Chip applicability: `gpu::kepler_hal_slot_map` gates all six slots by
//! `chip_bits = 0x38000` (`GK104_CHIP_MASK | GK106_CHIP_MASK | GK107_CHIP_MASK`)
//! under local mask `0x1ffb8000` followed by the word-1 mask `0x23ebe43f`, from
//! installers `_nv003106rm` (slots `0x538/0x540/0x548`) and `_nv003107rm`
//! (slots `0x8c0/0x958/0x758`). The same symbols are therefore selected for
//! GK104, GK106 and GK107. GK110's slot `0x960` (`_nv020861rm`) is a different
//! operation and is not used here; no GK110/GK208/GK110-only branch is treated
//! as a GK10x default.
//!
//! These bodies emit no RAMFC words and no direct MMIO operations; the
//! already-merged `kepler_ramfc` and `kepler_channel` encoders are left
//! untouched and this module never imports them. All memory/MMIO effects
//! belong to the backend adapters; the tests reuse `kepler_hal_slot_map` to
//! verify the GK104/GK106/GK107 gate.
//!
//! Resource-ownership contract: `fifo_channel_destroy_mem_gk104` follows the
//! 470 traversal filter (`object_dynamic_active` or `object_flag_ab3`) at call
//! time, so a backend that later reports an allocated object ineligible leaves
//! its slots untouched. An adapter that owns memory or mappings must keep the
//! allocation-time device eligibility stable through cleanup, or explicitly
//! retain and reconcile handles of objects skipped by that filter before
//! discarding or reusing the state. Cleanup must also use the allocation-time
//! traversal scope, not only per-object eligibility: the class index,
//! `class_capability`, `class_owner`/`object_bit_index` mask view and the
//! `device_log_predicate` result must be unchanged. When the predicate is false
//! at teardown, a non-sentinel `fifo_channel_destroy_mem_gk104` (and the other
//! `setup_class_walk` users) starts at `device.object` and visits only that
//! object, leaving handles recorded on the class owner or other class objects
//! untouched even if all objects remain eligible; repeating destroy under that
//! narrower view still does not release them. `fifo_release_channel_gk104` is
//! the 470 exception: it does not use `setup_class_walk`; for non-sentinel
//! `class_index != 0x20` it starts at `class_owner` and advances through the
//! mask (sentinel `0x20` starts at `device.object` with zero mask), and the
//! predicate only gates its trailing `trace_release(device, 1)`. Allocation
//! failures likewise do not
//! roll back handles already written to the state: a caller must retain that
//! state for teardown or reconcile the live handles itself (an error is not a
//! rollback, and retrying allocation is not a recovery guarantee).
//!
//! One 470 sibling divergence is preserved and documented at
//! `fifo_release_channel_gk104`: `_nv020715rm` logs marker `(1, 1, 1)`, starts
//! at the class owner for non-sentinel `class_index != 0x20` (sentinel `0x20`
//! starts at `device.object` with zero mask) and calls `_nv023635rm(dev, 0)`
//! regardless of `_nv023551rm`; the predicate only gates the trailing
//! `_nv023635rm(dev, 1)`, and its mask walk always advances.
//!
//! Trace tags are read from the exact `.rodata` relocation addends; 470
//! rotates them one `0x20` slot before each body's own name: alloc uses
//! `fifoChannelDestroyMem_GK104`, destroy uses `fifoReleaseChannel_GK104`,
//! release uses `fifoCommitEngineContext_GK104`, HW-state alloc uses
//! `fifoChannelAllocMem_GK104`, in-use uses `" "`, unpark uses
//! `RECOGNIZED_ACCESS_TYPE`.
//!
//! Storage bounds: the class-object bit scan covers `KEPLER_CLASS_MASK_BITS`
//! (32) bits, while the per-subdevice arrays are 8 entries: 470
//! `chan+0x5a8`, `+0x5e8` and `+0x628` are `0x40` bytes apart (8 qwords; the
//! next field `+0x668` follows `+0x628 + 0x40`), and `+0x790` is 8 u32 flags
//! (`0x20` bytes; `_nv009627rm` reads the following dword at `+0x7b0`). This
//! matches `NV_MAX_SUBDEVICES 8` (`nvlimits.h:34` in the 470 source tree).
//! `object_index` (`+0xd08`) indexes these 8-entry arrays and must return
//! `< KEPLER_MAX_SUBDEVICES`.
//!
//! Direct callees (all checked with `st_value`/size before reading):
//! - Generic log / trace / assert helpers, modeled as backend calls:
//!   `_nv023631rm` (`0x2f400`, 237 B, trace-nesting enter; the tag string is an
//!   unused argument in its body), `_nv023635rm` (`0x2e6a0`, 212 B, trace
//!   release), `_nv032177rm` (`0xf580`, 66 B, variadic log `(module, code, ...)`),
//!   `_nv031507rm` (`0x7617b0`, 9 B, assertion tail call) and `_nv031509rm`
//!   (`0x7617c0`, 9 B, assertion with a status argument).
//! - Class / object registry helpers, modeled by narrow queries:
//!   `_nv023556rm` (`0x26e10`, 109 B, class capability mask),
//!   `_nv023587rm` (`0x27d80`, 170 B, class owner/parent lookup),
//!   whose `+0xcf4` field is a GPU bit index (rotation count, not a mask),
//!   `_nv023551rm` (`0x2e690`, 7 B -> `_nv023552rm`, logging predicate),
//!   `_nv023586rm` (`0x27830`, 147 B; its bit scan is reproduced in
//!   `next_class_object`, its class-object table lookup is
//!   `object_for_class_bit`), `_nv023605rm` (`0x27d70`, 7 B, `[obj+0xd08]`)
//!   and `_nv023604rm` (`0x277b0`, 77 B, popcount of the class capability).
//!   `[engine+0x1b8]` is read directly and modeled as `object_1b8`.
//!   `_nv023586rm` advances its cursor past the found bit (`27868..2786b`)
//!   and returns NULL when no class-table entry for that bit has a non-null
//!   target (`278a9..278c2`); all six callers terminate their walk on that
//!   NULL (`je` after `call _nv023586rm`). The backend enforces a non-null
//!   `KeplerObjRef` for every set bit of a computed class mask;
//!   `next_class_object` returns `None` only when no set bit remains.
//! - Functional helpers outside this package, modeled as narrow primitives:
//!   `_nv029552rm` (`0x4252f0`, 835 B, channel instance-memory mapping),
//!   `_nv029554rm` (`0x429010`, 1198 B, extend/configure mapping slot),
//!   `_nv029558rm` (`0x427460`, 26 B, release reference at `+0x84`),
//!   `_nv029562rm` (`0x426c90`, 1300 B, unmap/destroy mapped object),
//!   `_nv029551rm` (`0x428f80`, 131 B, attach/validate descriptor),
//!   `_nv029563rm` (`0x427840`, 53 B, `[backing+0x68]`),
//!   `_nv029608rm` (`0x4267e0`, 113 B, store `[backing+0x6c]`),
//!   `_nv029606rm` (`0x429540`, 109 B, store `[backing+0x138]`),
//!   `_nv021770rm` (`0x7b40`, 37 B, linked-list lookup),
//!   `_nv039880rm` (`0x446650`, 489 B, deadline/timeout initializer feeding
//!   slot `0x8f8`), `_nv009627rm` (`0x3c8270`, 2303 B, `fifoSetChannelInUse`
//!   core over its pointer array and engine table).
//! - `_nv014440rm` (`0x3b6660`, 18 B, `channel == null ? 0xffffffff :
//!   [channel+0x508]`) is inlined as `channel_508` (the caller has already
//!   checked `channel != null`).
//! - `_nv000005rm` (`0x1367760`, 8-byte object) supplies the non-null default
//!   descriptor token `NV000005_HANDLE` used when the device class popcount is
//!   above one or `device+0xe3a` is non-zero.
//! - Chip-HAL slots called through `__x86_indirect_thunk_rax` after loading
//!   from `[control+0x170]` (or an object's `+0x1fb0` auxiliary HAL): `0xc58`,
//!   `0x930`, `0x938`, `0x330`, `0x1a8`, `0x8a0`, `0x988`, `0x920`, `0xa48`,
//!   `0x7d0`, `0x8f8`. Each is a backend method with the observed argument
//!   order and out-parameters.
//!
//! Object fields written below are documented with their 470 offsets. Large
//! state lives in the caller's `KeplerChannelState` / `KeplerDeviceState`
//! references; nothing is allocated on the heap and no `unsafe` is used.
//!
//! # Source comparison (`[S]`)
//!
//! Linux nouveau `drivers/gpu/drm/nouveau/nvkm/engine/fifo/gk104.c`
//! (`gk104_chan_ramfc_write` lines 84-107, `gk104_chan_userd` lines 118-122,
//! `gk104_chan` lines 124-131) covers the RAMFC write, USERD descriptor size
//! and the bind/unbind/start/stop/preempt function table, which are separate
//! from these six memory/lifecycle bodies. `gf100.c` (`gf100_chan_userd_clear`
//! line 118, `gf100_chan_preempt` line 41) likewise has no equivalent of these
//! six RM HAL bodies. Where nouveau writes overlapping RAMFC fields, the 470
//! disassembly above is authoritative; there is no same-name function for any
//! of the six bodies.
//!
//! # Observed hardware behavior (`[O]`)
//!
//! None. This code has never been executed on silicon, does not touch
//! `/dev/nvidia*`, does not load a module and does not clear Kepler's first
//! open `-EOPNOTSUPP`. Untested scope: live channel allocation, real MMIO/DMA
//! effects of the backend, and any hardware interaction with the six bodies.

use nv_rs_abi::NvStatus;

/// Width of the 470 class-object bit mask (`_nv023586rm` scan, bits 0..31).
pub const KEPLER_CLASS_MASK_BITS: u32 = 32;
/// Per-subdevice storage capacity: `+0x5a8/+0x5e8/+0x628` are 8 qwords
/// (`0x40` bytes each, ending at `+0x668`) and `+0x790` is 8 u32 flags
/// (`0x20` bytes, ending at `+0x7b0`); matches 470 `NV_MAX_SUBDEVICES 8`.
pub const KEPLER_MAX_SUBDEVICES: usize = 8;
/// 470 log module identifier used by every `_nv032177rm` call in these bodies.
pub const LOG_MODULE: u32 = 0xe0d9b63;
/// ELF address of `_nv000005rm`, the default non-null descriptor token.
pub const NV000005_HANDLE: u64 = 0x136_7760;
/// Mask `0xffff000000` tested against device `+0xad0` in the release special path.
pub const RELEASE_SPECIAL_AD0_MASK: u64 = 0xffff_000000;
/// `NvStatus` value returned by `fifoSetChannelInUse` before its core helper runs.
pub const CHANNEL_IN_USE_INITIAL_STATUS: u32 = 0xffff;
/// Status treated as non-fatal by `fifoReleaseChannel`'s slot `0x988` loop.
pub const RELEASE_SLOT_988_IGNORED: u32 = 0x21;

/// Opaque backend identity of a 470 device-class object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerObjRef(pub u16);

/// Opaque identity of a chip-HAL pointer held in an object's `+0x170` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerControlRef(pub u32);

/// Opaque identity returned by the `_nv021770rm` linked-list lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerListEntry(pub u32);

/// Diagnostic tag string passed to `_nv023631rm` (the helper ignores it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeplerTraceTag {
    /// `.rodata+0x135f070`: `"fifoReleaseChannel_GK104"`.
    FifoReleaseChannel,
    /// `.rodata+0x135f090`: `"fifoChannelDestroyMem_GK104"`.
    FifoChannelDestroyMem,
    /// `.rodata+0x135f0b0`: `"fifoChannelAllocMem_GK104"`.
    FifoChannelAllocMem,
    /// `.rodata+0x135f050`: `"fifoCommitEngineContext_GK104"`.
    FifoCommitEngineContext,
    /// `.rodata+0x135f0f0`: `" "`.
    Space,
    /// `.rodata+0x135efc0`: `"RECOGNIZED_ACCESS_TYPE"`.
    RecognizedAccessType,
}

/// Fields the six bodies read directly from their first (device) argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerDeviceState {
    /// Backend identity of this 470 device object.
    pub object: KeplerObjRef,
    /// `+0xd04`: selected device class index (`0x20` is the not-found sentinel).
    pub class_index: u32,
    /// `+0xe3a`: byte tested in `fifoChannelAllocMem` default-token selection.
    pub flag_e3a: bool,
    /// `+0xad0..+0xad7`: qword masked by `RELEASE_SPECIAL_AD0_MASK` in
    /// release. Its byte `+0xad5` (bits 40..47) is derived by `byte_ad5`;
    /// it is not stored as a separate field.
    pub field_ad0: u64,
    /// `+0xafe`: byte tested in release's special path.
    pub flag_afe: bool,
}

impl KeplerDeviceState {
    /// Minimal device state with all flag bytes clear.
    pub const fn new(object: KeplerObjRef, class_index: u32) -> Self {
        Self {
            object,
            class_index,
            flag_e3a: false,
            field_ad0: 0,
            flag_afe: false,
        }
    }

    /// Byte `+0xad5` (bits 40..47 of `field_ad0`), tested by release's
    /// special-path guard.
    pub const fn byte_ad5(&self) -> u8 {
        ((self.field_ad0 >> 40) & 0xff) as u8
    }
}

/// Fields the bodies read from the second argument (`+0x170` chip-HAL holder).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerDeviceControlState {
    /// Identity of the chip-HAL pointer stored at `+0x170`.
    pub reference: KeplerControlRef,
    /// `+0xfd4`: default identifier passed to `_nv029552rm`.
    pub field_fd4: u32,
    /// `+0xfd8`: default binding handle passed to `_nv029551rm` (unless the
    /// class-popcount/`+0xe3a` default token replaces it).
    pub field_fd8: u64,
    /// `+0xfe0`: byte selecting the `0x02000000` / `0x02000080` flags word.
    pub flag_fe0: u8,
}

impl KeplerDeviceControlState {
    /// Control state with zero default handle/id and flags word `0x02000000`.
    pub const fn new(reference: KeplerControlRef) -> Self {
        Self {
            reference,
            field_fd4: 0,
            field_fd8: 0,
            flag_fe0: 0,
        }
    }
}

/// One per-device channel memory slot (`chan+0x5a8[devidx]`'s contents).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerChannelMem {
    /// `+0x00`: backing object handle (`[slot]`).
    pub backing: u64,
    /// `+0x08`: mapping handle (first qword of the slot `_nv029554rm` receives).
    pub mapping: u64,
}

impl KeplerChannelMem {
    /// Zeroed slot contents (both handles clear, still present).
    pub const fn zeroed() -> Self {
        Self {
            backing: 0,
            mapping: 0,
        }
    }
}

/// Nested log-value chain read from `chan+0x2f8` and `chan+0x390`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerLogChain {
    /// `[chain+0x10]` (at the object reached through `+0xf8`).
    pub value_10: u32,
    /// `[[chain+0x00]+0x140]` (471 nested field path).
    pub value_140: u32,
}

impl KeplerLogChain {
    /// All values zero.
    pub const fn zeroed() -> Self {
        Self {
            value_10: 0,
            value_140: 0,
        }
    }
}

/// Per-device HW-state reference counted object (`arg4[devidx]` with `+0x10`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerHwStateRef {
    /// `+0x10`: reference counter incremented by `fifoChannelHwStateAlloc`.
    pub refcount: u32,
}

/// Caller-owned array of HW-state reference objects for `fifoChannelHwStateAlloc`.
pub struct KeplerHwStateRefs {
    /// Non-zero opaque token stored at `channel+0x7f0`.
    pub handle: u32,
    /// One reference object per subdevice index (`< KEPLER_MAX_SUBDEVICES`).
    pub refs: [KeplerHwStateRef; KEPLER_MAX_SUBDEVICES],
}

impl KeplerHwStateRefs {
    /// Empty reference array with the given stored handle.
    pub const fn new(handle: u32) -> Self {
        Self {
            handle,
            refs: [KeplerHwStateRef { refcount: 0 }; KEPLER_MAX_SUBDEVICES],
        }
    }
}

/// Channel state fields touched directly by the six bodies.
pub struct KeplerChannelState {
    /// `+0x504`: byte compared with `1` before release's special HAL probes.
    pub flag_504: u8,
    /// `+0x508`: channel identifier printed by release/unpark logs.
    pub field_508: u32,
    /// `+0x594`: multiplier applied to the slot `0x930` value.
    pub field_594: u32,
    /// `[[+0x598]+0x420]`: engine object; `None` when either pointer is null.
    pub engine_object: Option<KeplerObjRef>,
    /// `+0x5a8`: 8 qword per-subdevice channel-memory slots; `None` is the
    /// null pointer. The array occupies `+0x5a8..+0x5e8`.
    pub channel_mem: [Option<KeplerChannelMem>; KEPLER_MAX_SUBDEVICES],
    /// `+0x5e8`: 8 qword per-subdevice engine-context handles (`+0x5e8..+0x628`).
    pub mem_5e8: [u64; KEPLER_MAX_SUBDEVICES],
    /// `+0x628`: 8 qword per-subdevice mapping slots (`+0x628..+0x668`) used
    /// when `+0x668` is clear.
    pub mem_628: [u64; KEPLER_MAX_SUBDEVICES],
    /// `+0x668`: zero enables the `+0x628` mapping path (alloc's second
    /// `_nv029554rm` and destroy's `+0x628` release); non-zero skips `+0x628`.
    /// Both values still service `+0x5a8` and `+0x5e8`.
    pub flag_668: bool,
    /// `+0x790 + devidx*4`: 8 u32 flags (`+0x790..+0x7b0`); bit 2 (`0x4`)
    /// drives release slot `0x988`.
    pub flags_790: [u32; KEPLER_MAX_SUBDEVICES],
    /// `+0x7f0`: opaque handle stored by `fifoChannelHwStateAlloc`.
    pub field_7f0: u32,
    /// `+0x860`: argument passed to HAL slot `0x330`.
    pub field_860: u32,
    /// `+0x2f8`: log-value chain used by alloc error/finish logs.
    pub log_2f8: KeplerLogChain,
    /// `+0x390`: log-value chain used by release's special log.
    pub log_390: KeplerLogChain,
}

impl KeplerChannelState {
    /// Fresh channel state with no allocated memory, handles or log values.
    pub const fn new() -> Self {
        Self {
            flag_504: 0,
            field_508: 0,
            field_594: 0,
            engine_object: None,
            channel_mem: [None; KEPLER_MAX_SUBDEVICES],
            mem_5e8: [0; KEPLER_MAX_SUBDEVICES],
            mem_628: [0; KEPLER_MAX_SUBDEVICES],
            flag_668: false,
            flags_790: [0; KEPLER_MAX_SUBDEVICES],
            field_7f0: 0,
            field_860: 0,
            log_2f8: KeplerLogChain::zeroed(),
            log_390: KeplerLogChain::zeroed(),
        }
    }
}

impl Default for KeplerChannelState {
    fn default() -> Self {
        Self::new()
    }
}

/// Three-word wait/timeout structure filled by `_nv039880rm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeplerTimeout {
    /// `+0x00`: absolute deadline returned by the timer helper.
    pub deadline: u64,
    /// `+0x08`: flags copied from the caller's `ecx`.
    pub flags: u32,
    /// `+0x10`: context pointer, null for a plain timeout.
    pub object: u64,
}

/// Narrow hardware-independent backend for the external 470 helpers and HAL slots.
///
/// Each method documents the original symbol or slot it models. Implementations
/// must preserve the argument order and return/out-parameter contract; tests use
/// a recording implementation that can fail at any status-returning step.
pub trait KeplerChannelLifecycleBackend {
    /// `_nv023631rm(device, a, b, c, tag)` trace-nesting enter marker.
    fn trace_marker(
        &mut self,
        device: &KeplerDeviceState,
        a: u8,
        b: u8,
        c: u8,
        tag: KeplerTraceTag,
    );
    /// `_nv023635rm(device, flag)` trace-nesting release marker.
    fn trace_release(&mut self, device: &KeplerDeviceState, flag: u8);
    /// `_nv032177rm(module, code, ...)` log call; `a/b/c` are the explicit varargs.
    fn log(&mut self, module: u32, code: u32, a: u32, b: u32, c: u32);
    /// `_nv031507rm` assertion helper (no status argument).
    fn assert_fail(&mut self);
    /// `_nv031509rm(status)` assertion helper carrying a status argument.
    fn assert_status(&mut self, status: u32);

    /// `_nv023556rm(class_index)` class capability bit mask.
    fn class_capability(&mut self, class_index: u32) -> u32;
    /// `_nv023587rm(device)` class owner/parent object.
    fn class_owner(&mut self, device: &KeplerDeviceState) -> KeplerObjRef;
    /// `[owner+0xcf4]` GPU bit index of the object returned by `_nv023587rm`.
    ///
    /// This is the 470 bit position used as the rotation count
    /// (`rol r32, cl` / `shl 1, cl`), as also recorded in
    /// `src/nvidia/src/mmu/kepler_bus_aperture.rs` (`gpu_bit_cf4`), not a
    /// capability mask.
    fn object_bit_index(&mut self, obj: KeplerObjRef) -> u32;
    /// `_nv023551rm(device)` logging predicate.
    ///
    /// For `setup_class_walk` callers (`fifo_channel_alloc_mem_gk104`,
    /// `fifo_channel_destroy_mem_gk104`, `fifo_channel_hw_state_alloc_gk104`,
    /// `fifo_set_channel_in_use_gk104`, `fifo_unpark_channel_from_engine_gk104`),
    /// a non-sentinel device with true walks `class_owner` then
    /// `_nv023586rm(mask)` objects, while false visits only `device.object`.
    /// `fifo_release_channel_gk104` is the 470 exception: it does not use
    /// `setup_class_walk`; for non-sentinel `class_index != 0x20` it starts
    /// at `class_owner` and advances through the mask regardless of this
    /// predicate, which only gates its trailing
    /// `trace_release(device, 1)` (sentinel `0x20` starts at `device.object`
    /// with zero mask). Cleanup via
    /// `fifo_channel_destroy_mem_gk104` still requires the allocation-time
    /// predicate result (see its documentation).
    fn device_log_predicate(&mut self, device: &KeplerDeviceState) -> bool;
    /// `_nv023604rm(device)` popcount of `_nv023556rm(device+0xd04)`.
    fn device_class_popcount(&mut self, device: &KeplerDeviceState) -> u32;
    /// Class-object table lookup inside `_nv023586rm` for a set bit index.
    ///
    /// 470 `_nv023586rm` (`0x27830`) advances the cursor past `bit`
    /// (`27868..2786b`) and returns NULL when no class-table entry for `bit`
    /// has a non-null target (`278a9..278c2`); all six callers end the walk
    /// on NULL rather than skipping to later set bits. The computed class
    /// mask is expected to have a non-null table entry for every set bit, so
    /// the backend enforces that invariant by returning a non-null
    /// `KeplerObjRef` for every queried set bit; `next_class_object` returns
    /// `None` only when no set bit remains in the mask.
    fn object_for_class_bit(&mut self, bit: u32) -> KeplerObjRef;
    /// `_nv023605rm(obj)` -> `[obj+0xd08]`.
    ///
    /// The returned index directly indexes the 8-entry per-subdevice state
    /// arrays (470 has no bounds check); adapters must return a value
    /// `< KEPLER_MAX_SUBDEVICES` (8), not the 32-bit class-mask width.
    fn object_index(&mut self, obj: KeplerObjRef) -> u32;
    /// `[[obj+0xa0]+0x120]()` predicate: object eligibility for traversal.
    ///
    /// Any walk with a non-zero class mask consults this together with
    /// `object_flag_ab3` at call time. Destroy cleanup additionally requires
    /// the allocation-time traversal scope; see `fifo_channel_destroy_mem_gk104`
    /// for the resource-ownership consequence.
    fn object_dynamic_active(&mut self, obj: KeplerObjRef) -> bool;
    /// `[obj+0xab3]` byte flag: fallback eligibility when
    /// `object_dynamic_active` is false.
    fn object_flag_ab3(&mut self, obj: KeplerObjRef) -> bool;
    /// `[obj+0x2d8f]` byte flag.
    fn object_flag_2d8f(&mut self, obj: KeplerObjRef) -> bool;
    /// `[obj+0x1b8]` qword (zero when absent).
    fn object_1b8(&mut self, obj: KeplerObjRef) -> u64;
    /// `[[obj+0xa0]+0x338]()` object-control lookup.
    fn object_control(&mut self, obj: KeplerObjRef) -> KeplerControlRef;
    /// `[[obj+0x1fb0]+0x170]` auxiliary HAL lookup for slot `0x1a8`.
    fn object_aux_control(&mut self, obj: KeplerObjRef) -> KeplerControlRef;
    /// `[control+0xfe4]` timeout/millisecond field.
    fn control_fe4(&mut self, control: KeplerControlRef) -> u32;
    /// `[control+0xf88]` linked-list handle.
    fn control_f88(&mut self, control: KeplerControlRef) -> u32;
    /// `_nv021770rm(list, key)` linked-list lookup.
    fn list_lookup(&mut self, list: u32, key: u32) -> KeplerListEntry;
    /// `[entry + index*8 + 0x10]` per-device slot read.
    fn list_entry_slot(&mut self, entry: KeplerListEntry, index: u32) -> u64;

    /// HAL slot `0xc58(device, a, b)` -> bool.
    fn hal_slot_0xc58(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        a: u32,
        b: u32,
    ) -> bool;
    /// HAL slot `0x930(hal, out, arg)` -> writes `out`.
    fn hal_slot_0x930(&mut self, control: KeplerControlRef, out: &mut u32, arg: u32);
    /// HAL slot `0x938(device, hal, &low, &high)` -> status; writes both words.
    fn hal_slot_0x938(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        low: &mut u64,
        high: &mut u64,
    ) -> NvStatus;
    /// HAL slot `0x330(device, hal, channel+0x860, &channel+0x7f0)` -> status.
    fn hal_slot_0x330(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        channel: &mut KeplerChannelState,
    ) -> NvStatus;
    /// HAL slot `0x1a8(device, hal, value, arg)` -> status.
    fn hal_slot_0x1a8(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        value: u64,
        arg: u32,
    ) -> NvStatus;
    /// HAL slot `0x8a0(device, hal, channel)` -> status.
    fn hal_slot_0x8a0(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        channel: &mut KeplerChannelState,
    ) -> NvStatus;
    /// HAL slot `0x988(device, hal, channel)` -> status.
    fn hal_slot_0x988(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        channel: &mut KeplerChannelState,
    ) -> NvStatus;
    /// HAL slot `0x920(device, hal, channel, selector)` -> bool.
    fn hal_slot_0x920(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        channel: &mut KeplerChannelState,
        selector: u32,
    ) -> bool;
    /// HAL slot `0xa48(device, hal, 0, engine, 1, &flags)` -> status; writes flags.
    fn hal_slot_0xa48(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        engine: u32,
        flags_out: &mut u32,
    ) -> NvStatus;
    /// HAL slot `0x7d0(device, hal, engine, selector, 1)` -> status (ignored by callers).
    fn hal_slot_0x7d0(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        engine: u32,
        selector: u32,
    ) -> NvStatus;
    /// HAL slot `0x8f8(device, hal, channel, &timeout)` -> status.
    fn hal_slot_0x8f8(
        &mut self,
        control: KeplerControlRef,
        obj: KeplerObjRef,
        channel: &mut KeplerChannelState,
        timeout: &KeplerTimeout,
    ) -> NvStatus;

    /// `_nv029552rm(slot, obj, low, high, 1, 0, id, flags)` -> status.
    fn channel_mem_alloc(
        &mut self,
        slot: &mut KeplerChannelMem,
        obj: KeplerObjRef,
        out50: u64,
        out58: u64,
        id: u32,
        flags_word: u64,
    ) -> NvStatus;
    /// `_nv029554rm(&slot, backing, obj, offset, size)` -> status.
    fn channel_mem_extend(
        &mut self,
        slot: &mut u64,
        backing: u64,
        obj: KeplerObjRef,
        offset: u32,
        size: u32,
    ) -> NvStatus;
    /// `_nv029563rm(backing)` -> `[backing+0x68]`.
    fn channel_mem_get_68(&mut self, backing: u64) -> u32;
    /// `_nv029608rm(backing, value)` -> status (callers ignore it).
    fn channel_mem_set_6c(&mut self, backing: u64, value: u32) -> NvStatus;
    /// `_nv029551rm(backing, handle)` -> status.
    fn channel_mem_bind(&mut self, backing: u64, handle: u64) -> NvStatus;
    /// `_nv029606rm(backing, value)` -> status.
    fn channel_mem_set_138(&mut self, backing: u64, value: u64) -> NvStatus;
    /// `_nv029562rm(handle)` unmap/destroy.
    fn channel_mem_unmap(&mut self, handle: u64);
    /// `_nv029558rm(handle)` release/free.
    fn channel_mem_release(&mut self, handle: u64);

    /// `_nv009627rm(obj, control, array, count, flag5, flag6)` -> status.
    fn channel_in_use_core(
        &mut self,
        obj: KeplerObjRef,
        control: KeplerControlRef,
        array: u64,
        count: u32,
        flag5: u8,
        flag6: u8,
    ) -> NvStatus;

    /// `_nv039880rm(obj+0x1e60, &out, timeout_ms, flags)` timeout initialization.
    fn init_wait_timeout(
        &mut self,
        obj: KeplerObjRef,
        timeout_ms: u32,
        flags: u32,
    ) -> KeplerTimeout;
}

/// Reproduces `_nv023586rm`'s bit scan and cursor update; the per-bit table
/// lookup is delegated to the backend.
fn next_class_object<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    mask: u32,
    cursor: &mut u32,
) -> Option<KeplerObjRef> {
    let mut bit = *cursor;
    if bit >= KEPLER_CLASS_MASK_BITS {
        *cursor = KEPLER_CLASS_MASK_BITS;
        return None;
    }
    while bit < KEPLER_CLASS_MASK_BITS {
        if (mask >> bit) & 1 != 0 {
            *cursor = bit + 1;
            return Some(backend.object_for_class_bit(bit));
        }
        bit += 1;
    }
    *cursor = KEPLER_CLASS_MASK_BITS;
    None
}

/// Inline form of `_nv014440rm`: `channel == null ? 0xffffffff : [channel+0x508]`.
fn channel_508(channel: Option<&KeplerChannelState>) -> u32 {
    match channel {
        Some(channel) => channel.field_508,
        None => 0xffff_ffff,
    }
}

/// Shared class-mask calculation of the six bodies (`_nv023556rm`,
/// `_nv023587rm`, `[owner+0xcf4]` GPU bit index and `rol 0xfffffffe, cl`).
fn class_walk_mask<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
) -> (u32, u32) {
    let class_cap = backend.class_capability(device.class_index);
    let owner = backend.class_owner(device);
    let owner_bit_index = backend.object_bit_index(owner);
    let mask = (0xffff_fffeu32.rotate_left(owner_bit_index)) & class_cap;
    (class_cap, mask)
}

/// Shared class-walk setup of the five siblings (`alloc`, `destroy`,
/// `hw-state alloc`, `set in use`, `unpark`): sentinel class `0x20` logs
/// marker `(0, marker_b, 1)` on `device.object`; otherwise predicate true
/// logs `(1, marker_b, 1)`, starts at the class owner and releases trace
/// `(0)`, while predicate false logs `(0, marker_b, 1)` on `device.object`.
/// `fifo_release_channel_gk104` does not use this helper: for non-sentinel
/// `class_index != 0x20` its walk starts at `class_owner` and advances
/// through the mask regardless of the predicate; sentinel `0x20` starts at
/// `device.object` with zero mask (see its 470 divergence note).
struct ClassWalkSetup {
    mask: u32,
    loop_mode: u8,
    obj: KeplerObjRef,
}

fn setup_class_walk<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    tag: KeplerTraceTag,
    marker_b: u8,
) -> ClassWalkSetup {
    if device.class_index == 0x20 {
        backend.trace_marker(device, 0, marker_b, 1, tag);
        ClassWalkSetup {
            mask: 0,
            loop_mode: 0,
            obj: device.object,
        }
    } else {
        let (_, mask) = class_walk_mask(backend, device);
        if backend.device_log_predicate(device) {
            backend.trace_marker(device, 1, marker_b, 1, tag);
            let obj = backend.class_owner(device);
            backend.trace_release(device, 0);
            ClassWalkSetup {
                mask,
                loop_mode: 1,
                obj,
            }
        } else {
            backend.trace_marker(device, 0, marker_b, 1, tag);
            ClassWalkSetup {
                mask,
                loop_mode: 0,
                obj: device.object,
            }
        }
    }
}

/// Eligibility filter shared by all six walks: zero mask processes
/// unconditionally, otherwise `object_dynamic_active` or `object_flag_ab3`.
fn object_is_eligible<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    mask: u32,
    obj: KeplerObjRef,
) -> bool {
    if mask == 0 {
        true
    } else {
        backend.object_dynamic_active(obj) || backend.object_flag_ab3(obj)
    }
}

/// Shared destroy sequence for one mapped handle slot (`_nv029562rm` unmap,
/// `_nv029558rm` release, then clear the slot).
fn release_mapped_handle<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    handle: &mut u64,
) {
    if *handle != 0 {
        let value = *handle;
        backend.channel_mem_unmap(value);
        backend.channel_mem_release(value);
        *handle = 0;
    }
}

/// `fifoChannelAllocMem_GK104` (`_nv020206rm`, slot `0x538`).
///
/// Allocates/maps the per-device channel instance memory and configures it
/// through the HAL, following the 470 branch, loop and cleanup order. The
/// 470 argument `rcx` and `r9` are unused by the body.
///
/// Failure/partial-state contract: after the slot allocation call, a later
/// failure (for example `_nv029606rm`, bind, slot `0x1a8`, either
/// `_nv029554rm` call or HAL `0x8a0`) does not unmap or release the handles
/// already written to `channel`; the `_nv029606rm` error path also returns
/// before the usual cleanup markers. On any error the caller owns the state as
/// it stands and must preserve it and run `fifo_channel_destroy_mem_gk104`
/// under the original cleanup eligibility and original traversal scope
/// (unchanged class index, class capability/owner-bit mask and
/// `device_log_predicate` result), or explicitly reconcile the live
/// backing/mapping handles before discarding or retrying. Returning an error
/// is not a rollback, and retrying allocation is not a recovery guarantee.
pub fn fifo_channel_alloc_mem_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    control: &KeplerDeviceControlState,
    flags: u32,
    channel: Option<&mut KeplerChannelState>,
) -> NvStatus {
    let channel = match channel {
        Some(channel) => channel,
        None => {
            backend.log(LOG_MODULE, 0x0b120000, 0, 0, 0);
            backend.assert_fail();
            return NvStatus::INVALID_ARGUMENT;
        }
    };

    if flags & 3 != 0 {
        backend.log(LOG_MODULE, 0x0b170000, 0, 0, 0);
        backend.assert_fail();
        return NvStatus::INVALID_ARGUMENT;
    }

    let slot_a = (flags >> 4) & 3;
    let slot_b = (flags >> 28) & 3;
    if !backend.hal_slot_0xc58(control.reference, device.object, slot_a, slot_b) {
        return NvStatus::INVALID_ARGUMENT;
    }

    // 470 stores this first slot-0x930 dword at `[rbp+0x44]` (`3cbc5e`) and
    // never reads it again in this body; the later slot-0x930 call writes
    // `[rbp+0x4c]`. The output is dead in 470, but the call and out pointer
    // are preserved.
    let mut out44: u32 = 0;
    backend.hal_slot_0x930(control.reference, &mut out44, 0);

    let mut handle: u64 = control.field_fd8;
    let mut id: u32 = control.field_fd4;
    if backend.device_class_popcount(device) > 1 || device.flag_e3a {
        handle = NV000005_HANDLE;
        id = 1;
    }

    let mut out50: u64 = 0;
    let mut out58: u64 = 0;
    let status = backend.hal_slot_0x938(control.reference, device.object, &mut out50, &mut out58);
    if status.0 != 0 {
        backend.log(LOG_MODULE, 0x0b4e0000, 0, 0, 0);
        backend.log(LOG_MODULE, 0x0bd10000, 0, 0, 0);
        return status;
    }

    let mut flags_word: u64 = if control.flag_fe0 == 0 {
        0x0200_0000
    } else {
        0x0200_0080
    };
    let mut out10: u64 = 0;
    if let Some(engine) = channel.engine_object {
        let value_1b8 = backend.object_1b8(engine);
        if value_1b8 != 0 {
            out10 = value_1b8;
            flags_word |= 0x10_0000_0000;
        }
    }

    let ClassWalkSetup {
        mask,
        loop_mode,
        mut obj,
    } = setup_class_walk(backend, device, KeplerTraceTag::FifoChannelDestroyMem, 1);
    let mut iter_cursor: u32 = 0;

    loop {
        if object_is_eligible(backend, mask, obj) {
            let object_control = backend.object_control(obj);
            let aux_control = backend.object_aux_control(obj);
            let dev_index = backend.object_index(obj) as usize;
            let slot = match channel.channel_mem[dev_index].as_mut() {
                Some(slot) => slot,
                None => {
                    backend.log(
                        LOG_MODULE,
                        0x0b671100,
                        channel.log_2f8.value_140,
                        channel.log_2f8.value_10,
                        0,
                    );
                    finish_alloc_tail(backend, device, loop_mode);
                    return NvStatus::OK;
                }
            };

            let alloc_status = backend.channel_mem_alloc(slot, obj, out50, out58, id, flags_word);
            if alloc_status.0 != 0 {
                backend.log(LOG_MODULE, 0x0b710000, 0, 0, 0);
                return finish_alloc_error(backend, device, loop_mode, alloc_status);
            }

            let value_68 = backend.channel_mem_get_68(slot.backing);
            if value_68 == 1 && backend.object_flag_2d8f(obj) {
                let _ = backend.channel_mem_set_6c(slot.backing, 0);
            }
            if out10 != 0 {
                let set_status = backend.channel_mem_set_138(slot.backing, out10);
                if set_status.0 != 0 {
                    backend.log(LOG_MODULE, 0x0b7d1000, set_status.0, 0, 0);
                    backend.assert_status(set_status.0);
                    backend.log(LOG_MODULE, 0x0bd10000, 0, 0, 0);
                    return set_status;
                }
            }
            let bind_status = backend.channel_mem_bind(slot.backing, handle);
            if bind_status.0 != 0 {
                backend.log(
                    LOG_MODULE,
                    0x0b901100,
                    channel.log_2f8.value_140,
                    channel.log_2f8.value_10,
                    0,
                );
                return finish_alloc_error(backend, device, loop_mode, bind_status);
            }
            let slot_status = backend.hal_slot_0x1a8(aux_control, obj, slot.backing, 0);
            if slot_status.0 != 0 {
                backend.log(LOG_MODULE, 0x0b870000, 0, 0, 0);
                backend.assert_fail();
                return finish_alloc_error(backend, device, loop_mode, slot_status);
            }
            let backing = slot.backing;
            let extend_status =
                backend.channel_mem_extend(&mut slot.mapping, backing, obj, 0, 0x200);
            if extend_status.0 != 0 {
                backend.log(LOG_MODULE, 0x0b9a0000, 0, 0, 0);
                return finish_alloc_error(backend, device, loop_mode, extend_status);
            }

            if !channel.flag_668 {
                let check_index = backend.object_index(obj) as usize;
                if channel.mem_628[check_index] != 0 {
                    backend.log(LOG_MODULE, 0x0ba10000, 0, 0, 0);
                    backend.assert_fail();
                }
                let list = backend.control_f88(object_control);
                let entry = backend.list_lookup(list, 0);
                let dest_index = backend.object_index(obj) as usize;
                let mut out4c: u32 = 0;
                backend.hal_slot_0x930(object_control, &mut out4c, 0);
                let offset = out4c.wrapping_mul(channel.field_594);
                let entry_index = backend.object_index(obj) as usize;
                let list_value = backend.list_entry_slot(entry, entry_index as u32);
                let mem_status = backend.channel_mem_extend(
                    &mut channel.mem_628[dest_index],
                    list_value,
                    obj,
                    offset,
                    out4c,
                );
                if mem_status.0 != 0 {
                    backend.log(LOG_MODULE, 0x0ba80000, 0, 0, 0);
                    return finish_alloc_error(backend, device, loop_mode, mem_status);
                }
            }

            let slot_8a0_status = backend.hal_slot_0x8a0(object_control, obj, channel);
            if slot_8a0_status.0 != 0 {
                backend.log(LOG_MODULE, 0x0bb00000, 0, 0, 0);
                return finish_alloc_error(backend, device, loop_mode, slot_8a0_status);
            }
        }

        if loop_mode == 0 {
            finish_alloc_tail(backend, device, loop_mode);
            return NvStatus::OK;
        }
        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => {
                finish_alloc_tail(backend, device, loop_mode);
                return NvStatus::OK;
            }
        }
    }
}

/// Shared closing tail of `fifo_channel_alloc_mem_gk104` for normal loop
/// exits, the null-slot early return and error cleanup: optional trace
/// release, marker `(loop_mode, 1, 0)` and the ignored control lookup.
fn finish_alloc_tail<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    loop_mode: u8,
) {
    if loop_mode != 0 {
        backend.trace_release(device, 1);
    }
    backend.trace_marker(
        device,
        loop_mode,
        1,
        0,
        KeplerTraceTag::FifoChannelDestroyMem,
    );
    let _ = backend.object_control(device.object);
}

/// Error cleanup shared by `fifoChannelAllocMem` failure paths that reach
/// `3cc0d8`: optional release, marker, ignored control lookup, two logs.
fn finish_alloc_error<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    loop_mode: u8,
    status: NvStatus,
) -> NvStatus {
    finish_alloc_tail(backend, device, loop_mode);
    backend.log(LOG_MODULE, 0x0bc70000, 0, 0, 0);
    backend.log(LOG_MODULE, 0x0bd10000, 0, 0, 0);
    status
}

/// `fifoChannelDestroyMem_GK104` (`_nv020216rm`, slot `0x540`).
///
/// Releases the per-device channel memory mapping and engine-context handles
/// in the 470 order. The 470 body has no return value; a null channel argument
/// logs `0xc060000`, asserts, and returns.
///
/// Cleanup eligibility: an object is serviced only when the call-time class
/// mask is zero or (`object_dynamic_active` or `object_flag_ab3`) is true.
/// Handles belonging to an object that the backend reports ineligible are
/// skipped, and repeating destroy under the same view does not recover them.
/// A resource-owning adapter must preserve the allocation-time device
/// eligibility for cleanup, or explicitly retain and reconcile the skipped
/// handles before discarding or reusing the state.
///
/// Traversal scope is also part of the cleanup precondition: for
/// `class_index != 0x20`, `device_log_predicate(device) == false` logs marker
/// `(0, 1, 1)`, starts at `device.object` and visits only that one object,
/// whereas true logs `(1, 1, 1)`, starts at `class_owner(device)` and walks
/// the mask objects. Thus destroying with a false predicate after a
/// predicate-true allocation leaves handles on the class owner/other class
/// objects untouched even when every object stays eligible, and repeating
/// destroy under that narrower view still does not release them. Callers must
/// reproduce the allocation-time class mask and predicate view for cleanup, or
/// explicitly reconcile those handles.
pub fn fifo_channel_destroy_mem_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    channel: Option<&mut KeplerChannelState>,
) {
    let channel = match channel {
        Some(channel) => channel,
        None => {
            backend.log(LOG_MODULE, 0x0c060000, 0, 0, 0);
            backend.assert_fail();
            return;
        }
    };

    let ClassWalkSetup {
        mask,
        loop_mode,
        mut obj,
    } = setup_class_walk(backend, device, KeplerTraceTag::FifoReleaseChannel, 1);
    let mut iter_cursor: u32 = 0;

    loop {
        if object_is_eligible(backend, mask, obj) {
            let _ = backend.object_control(obj);
            if !channel.flag_668 {
                let index = backend.object_index(obj) as usize;
                release_mapped_handle(backend, &mut channel.mem_628[index]);
            }
            let index = backend.object_index(obj) as usize;
            if let Some(slot) = channel.channel_mem[index].as_mut() {
                release_mapped_handle(backend, &mut slot.mapping);
                release_mapped_handle(backend, &mut slot.backing);
            }
            let index = backend.object_index(obj) as usize;
            if channel.mem_5e8[index] != 0 {
                let handle = channel.mem_5e8[index];
                backend.channel_mem_release(handle);
                channel.mem_5e8[index] = 0;
            }
        }

        if loop_mode == 0 {
            backend.trace_marker(device, 0, 1, 0, KeplerTraceTag::FifoReleaseChannel);
            return;
        }
        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => {
                backend.trace_release(device, 1);
                backend.trace_marker(device, 1, 1, 0, KeplerTraceTag::FifoReleaseChannel);
                return;
            }
        }
    }
}

/// `fifoReleaseChannel_GK104` (`_nv020715rm`, slot `0x548`).
///
/// Probes the release HAL selectors, then walks the class-mask objects and
/// calls slot `0x988` for channels whose `+0x790[devidx] & 4` flag is set.
/// The return value starts at the class capability in the non-sentinel path
/// and at zero in the sentinel path; any slot `0x988` call overwrites it.
///
/// 470 divergence from the five sibling bodies: `_nv020715rm` always logs
/// marker `(1, 1, 1)` and starts the walk at `_nv023587rm(dev)` followed by
/// `_nv023635rm(dev, 0)` when `class_index != 0x20`, regardless of
/// `_nv023551rm`; the predicate result is stored only in `[rbp+0xc]`
/// (`3cc9f4..3cca1d`) and gates the trailing `_nv023635rm(dev, 1)` after the
/// walk (`3cc8b8..3cc8cd`). The walk always advances through
/// `_nv023586rm(mask, &iter)` (`3cc8a0..3cc8b2`), independent of that
/// predicate. This module preserves that exact control flow rather than
/// sharing the sibling setup helper.
pub fn fifo_release_channel_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    control: &KeplerDeviceControlState,
    channel: &mut KeplerChannelState,
) -> NvStatus {
    if channel.flag_504 == 1
        && (device.field_ad0 & RELEASE_SPECIAL_AD0_MASK) == 0
        && device.byte_ad5() == 0
        && !device.flag_afe
    {
        let selectors = [1u32, 2, 4];
        for selector in selectors {
            if backend.hal_slot_0x920(control.reference, device.object, channel, selector) {
                backend.log(
                    LOG_MODULE,
                    0x0cca1100,
                    channel.log_390.value_10,
                    channel.field_508,
                    0,
                );
                break;
            }
        }
    }

    // Divergence documented in the function comment above: 470 `_nv020715rm`
    // stores `_nv023551rm` via `setne` into `[rbp+0xc]` (`3cca07..3cca1a`),
    // always passes esi=1, edx=1, ecx=1 to `_nv023631rm`
    // (`3cc9fb..3cca1d`), unconditionally sets `r15 = _nv023587rm(dev)` and
    // calls `_nv023635rm(dev, 0)` (`3cca22..3cca32`), and only tests
    // `[rbp+0xc]` for the trailing release (`3cc8b8..3cc8cd`).
    let (mut status, mask, loop_mode, mut obj) = if device.class_index == 0x20 {
        backend.trace_marker(device, 1, 1, 1, KeplerTraceTag::FifoCommitEngineContext);
        (0u32, 0u32, 0u8, device.object)
    } else {
        let (class_cap, mask) = class_walk_mask(backend, device);
        let loop_mode = u8::from(backend.device_log_predicate(device));
        backend.trace_marker(device, 1, 1, 1, KeplerTraceTag::FifoCommitEngineContext);
        let obj = backend.class_owner(device);
        backend.trace_release(device, 0);
        (class_cap, mask, loop_mode, obj)
    };
    let mut iter_cursor: u32 = 0;

    loop {
        if object_is_eligible(backend, mask, obj) {
            let object_control = backend.object_control(obj);
            let index = backend.object_index(obj) as usize;
            if channel.flags_790[index] & 4 != 0 {
                let call_status = backend.hal_slot_0x988(object_control, obj, channel);
                status = call_status.0;
                if status != 0 && status != RELEASE_SLOT_988_IGNORED {
                    backend.log(
                        LOG_MODULE,
                        0x0ce41110,
                        channel.field_508,
                        channel.field_508,
                        status,
                    );
                }
            }
        }

        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => break,
        }
    }

    if loop_mode != 0 {
        backend.trace_release(device, 1);
    }
    backend.trace_marker(device, 1, 1, 0, KeplerTraceTag::FifoCommitEngineContext);
    NvStatus(status)
}

/// `fifoChannelHwStateAlloc_GK104` (`_nv020256rm`, slot `0x8c0`).
///
/// Stores `hw_state`'s handle in `channel+0x7f0` (or asks HAL slot `0x330` to
/// allocate it when absent), then, when `KeplerHwStateRefs` is supplied,
/// increments the per-subdevice `+0x10` counters in its array. Returns the
/// HAL `0x330` status or 0.
pub fn fifo_channel_hw_state_alloc_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    control: &KeplerDeviceControlState,
    channel: &mut KeplerChannelState,
    mut hw_state: Option<&mut KeplerHwStateRefs>,
) -> NvStatus {
    let handle = match hw_state.as_deref() {
        Some(refs) => refs.handle,
        None => 0,
    };
    channel.field_7f0 = handle;
    if hw_state.is_none() {
        let status = backend.hal_slot_0x330(control.reference, device.object, channel);
        if status.0 != 0 {
            return status;
        }
    }

    let ClassWalkSetup {
        mask,
        loop_mode,
        mut obj,
    } = setup_class_walk(backend, device, KeplerTraceTag::FifoChannelAllocMem, 1);
    let mut iter_cursor: u32 = 0;

    loop {
        if object_is_eligible(backend, mask, obj) {
            if let Some(refs) = hw_state.as_deref_mut() {
                let index = backend.object_index(obj) as usize;
                refs.refs[index].refcount = refs.refs[index].refcount.wrapping_add(1);
            }
        }

        if loop_mode == 0 {
            break;
        }
        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => {
                backend.trace_release(device, 1);
                break;
            }
        }
    }

    backend.trace_marker(device, loop_mode, 1, 0, KeplerTraceTag::FifoChannelAllocMem);
    NvStatus::OK
}

/// `fifoSetChannelInUse_GK104` (`_nv020862rm`, slot `0x958`).
///
/// Walks the class-mask objects and calls `_nv009627rm(obj, control, array,
/// count, flag5, flag6)` for each active one. The initial status is `0xffff`;
/// each core-helper result replaces it, so a walk that processes no object
/// returns the initial `0xffff`. The 470 second argument (`rsi`) is unused by
/// the body.
pub fn fifo_set_channel_in_use_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    array: u64,
    count: u32,
    flag5: u8,
    flag6: u8,
) -> NvStatus {
    let ClassWalkSetup {
        mask,
        loop_mode,
        mut obj,
    } = setup_class_walk(backend, device, KeplerTraceTag::Space, 0);
    let mut iter_cursor: u32 = 0;

    let mut status = CHANNEL_IN_USE_INITIAL_STATUS;
    loop {
        if object_is_eligible(backend, mask, obj) {
            let object_control = backend.object_control(obj);
            let call_status =
                backend.channel_in_use_core(obj, object_control, array, count, flag5, flag6);
            status = call_status.0;
            if status != 0 {
                if loop_mode != 0 {
                    backend.trace_release(device, 1);
                }
                break;
            }
        }

        if loop_mode == 0 {
            break;
        }
        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => {
                backend.trace_release(device, 1);
                break;
            }
        }
    }

    backend.trace_marker(device, loop_mode, 0, 0, KeplerTraceTag::Space);
    let _ = backend.object_control(device.object);
    NvStatus(status)
}

/// `fifoUnparkChannelFromEngine_GK104` (`_nv020918rm`, slot `0x758`).
///
/// Walks the class-mask objects, asks slot `0xa48` to unpark the engine, arms
/// the timeout helper, probes slot `0x920`, then calls slot `0x8f8` and
/// slot `0x7d0` in the exact 470 order. The 470 second argument (`rsi`) is
/// unused by the body.
pub fn fifo_unpark_channel_from_engine_gk104<B: KeplerChannelLifecycleBackend + ?Sized>(
    backend: &mut B,
    device: &KeplerDeviceState,
    engine: u32,
    mut channel: Option<&mut KeplerChannelState>,
) -> NvStatus {
    let ClassWalkSetup {
        mask,
        loop_mode,
        mut obj,
    } = setup_class_walk(backend, device, KeplerTraceTag::RecognizedAccessType, 0);
    let mut iter_cursor: u32 = 0;

    let mut status = NvStatus::OK;
    loop {
        if object_is_eligible(backend, mask, obj) {
            let object_control = backend.object_control(obj);
            let mut flags_out: u32 = 0;
            let unpark_status = backend.hal_slot_0xa48(object_control, obj, engine, &mut flags_out);
            status = unpark_status;
            if unpark_status.0 != 0 {
                backend.log(LOG_MODULE, 0x17931000, unpark_status.0, 0, 0);
                backend.assert_status(unpark_status.0);
                break;
            }
            let ch = match channel.as_deref_mut() {
                Some(ch) => ch,
                None => {
                    backend.log(LOG_MODULE, 0x17950000, 0, 0, 0);
                    status = NvStatus::INVALID_ARGUMENT;
                    backend.assert_fail();
                    break;
                }
            };
            let timeout_ms = backend.control_fe4(object_control);
            let timeout = backend.init_wait_timeout(obj, timeout_ms, 0);
            let _ = backend.hal_slot_0x7d0(object_control, obj, engine, 1);
            if backend.hal_slot_0x920(object_control, obj, ch, 2) {
                let channel_id = channel_508(Some(ch));
                backend.log(LOG_MODULE, 0x17a81100, channel_id, flags_out, 0);
            }
            let wait_status = backend.hal_slot_0x8f8(object_control, obj, ch, &timeout);
            status = wait_status;
            let _ = backend.hal_slot_0x7d0(object_control, obj, engine, 0);
            if wait_status.0 != 0 {
                break;
            }
        }

        if loop_mode == 0 {
            break;
        }
        match next_class_object(backend, mask, &mut iter_cursor) {
            Some(next) => obj = next,
            None => {
                break;
            }
        }
    }

    if loop_mode != 0 {
        backend.trace_release(device, 1);
    }
    backend.trace_marker(
        device,
        loop_mode,
        0,
        0,
        KeplerTraceTag::RecognizedAccessType,
    );
    status
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::kepler_hal_slot_map::{
        find_chip_override_slots, GK104_CHIP_MASK, GK106_CHIP_MASK, GK107_CHIP_MASK,
    };
    use std::vec;
    use std::vec::Vec;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Call {
        Marker {
            a: u8,
            b: u8,
            c: u8,
            tag: KeplerTraceTag,
        },
        Release {
            flag: u8,
        },
        Log {
            code: u32,
            a: u32,
            b: u32,
            c: u32,
        },
        Assert,
        AssertStatus(u32),
        ClassCap(u32),
        ClassOwner,
        ObjCap(KeplerObjRef),
        Predicate,
        Popcount,
        ObjectForBit(u32),
        ObjectIndex(KeplerObjRef),
        DynamicActive(KeplerObjRef),
        FlagAb3(KeplerObjRef),
        Flag2d8f(KeplerObjRef),
        OneB8(KeplerObjRef),
        ObjectControl(KeplerObjRef),
        AuxControl(KeplerObjRef),
        ControlFe4(KeplerControlRef),
        ControlF88(KeplerControlRef),
        ListLookup(u32, u32),
        ListEntry(KeplerListEntry, u32),
        C58 {
            a: u32,
            b: u32,
        },
        S930 {
            arg: u32,
        },
        S938,
        S330,
        S1a8 {
            value: u64,
            arg: u32,
        },
        S8a0,
        S988,
        S920 {
            selector: u32,
        },
        Sa48 {
            engine: u32,
        },
        S7d0 {
            engine: u32,
            selector: u32,
        },
        S8f8,
        MemAlloc {
            obj: KeplerObjRef,
            out50: u64,
            out58: u64,
            id: u32,
            flags: u64,
        },
        MemExtend {
            old: u64,
            backing: u64,
            obj: KeplerObjRef,
            offset: u32,
            size: u32,
        },
        MemGet68 {
            backing: u64,
        },
        MemSet6c {
            backing: u64,
            value: u32,
        },
        MemBind {
            backing: u64,
            handle: u64,
        },
        MemSet138 {
            backing: u64,
            value: u64,
        },
        MemUnmap(u64),
        MemRelease(u64),
        InUseCore {
            obj: KeplerObjRef,
            array: u64,
            count: u32,
            flag5: u8,
            flag6: u8,
        },
        Timeout {
            obj: KeplerObjRef,
            timeout_ms: u32,
            flags: u32,
        },
    }

    fn marker(a: u8, b: u8, c: u8, tag: KeplerTraceTag) -> Call {
        Call::Marker { a, b, c, tag }
    }

    fn release(flag: u8) -> Call {
        Call::Release { flag }
    }

    fn log(code: u32, a: u32, b: u32, c: u32) -> Call {
        Call::Log { code, a, b, c }
    }

    struct Recorder {
        calls: Vec<Call>,
        class_cap: u32,
        owner: KeplerObjRef,
        owner_bit_index: u32,
        predicate: bool,
        popcount: u32,
        objects: Vec<(u32, KeplerObjRef)>,
        indices: Vec<(KeplerObjRef, u32)>,
        dynamic: Vec<(KeplerObjRef, bool)>,
        flag_ab3: Vec<(KeplerObjRef, bool)>,
        flag_2d8f: Vec<(KeplerObjRef, bool)>,
        one_b8: u64,
        controls: Vec<(KeplerObjRef, KeplerControlRef)>,
        aux_control: KeplerControlRef,
        control_fe4: u32,
        control_f88: u32,
        list_entry: KeplerListEntry,
        list_values: Vec<(u32, u64)>,
        c58: bool,
        s930: u32,
        s938_status: NvStatus,
        s938_low: u64,
        s938_high: u64,
        s330_status: NvStatus,
        s330_field_7f0: Option<u32>,
        s1a8_status: NvStatus,
        s8a0_status: NvStatus,
        s988_status: NvStatus,
        s920: bool,
        sa48_status: NvStatus,
        sa48_flags: u32,
        s7d0_status: NvStatus,
        s8f8_status: NvStatus,
        mem_alloc_status: NvStatus,
        mem_alloc_backing: u64,
        mem_extend_status: NvStatus,
        mem_extend_write: Option<u64>,
        mem_extend_second_write: Option<u64>,
        mem_extend_calls: u32,
        mem_get68: u32,
        mem_set6c_status: NvStatus,
        mem_bind_status: NvStatus,
        mem_set138_status: NvStatus,
        in_use_status: NvStatus,
        timeout: KeplerTimeout,
        fail_at: Option<usize>,
        fail_status: NvStatus,
    }

    impl Recorder {
        fn new() -> Self {
            Self {
                calls: Vec::new(),
                class_cap: 0,
                owner: KeplerObjRef(0x12),
                owner_bit_index: 0,
                predicate: false,
                popcount: 1,
                objects: Vec::new(),
                indices: Vec::new(),
                dynamic: Vec::new(),
                flag_ab3: Vec::new(),
                flag_2d8f: Vec::new(),
                one_b8: 0,
                controls: Vec::new(),
                aux_control: KeplerControlRef(0x23),
                control_fe4: 0,
                control_f88: 0,
                list_entry: KeplerListEntry(0x77),
                list_values: Vec::new(),
                c58: true,
                s930: 0,
                s938_status: NvStatus::OK,
                s938_low: 0,
                s938_high: 0,
                s330_status: NvStatus::OK,
                s330_field_7f0: None,
                s1a8_status: NvStatus::OK,
                s8a0_status: NvStatus::OK,
                s988_status: NvStatus::OK,
                s920: false,
                sa48_status: NvStatus::OK,
                sa48_flags: 0,
                s7d0_status: NvStatus::OK,
                s8f8_status: NvStatus::OK,
                mem_alloc_status: NvStatus::OK,
                mem_alloc_backing: 0x3000,
                mem_extend_status: NvStatus::OK,
                mem_extend_write: None,
                mem_extend_second_write: None,
                mem_extend_calls: 0,
                mem_get68: 0,
                mem_set6c_status: NvStatus::OK,
                mem_bind_status: NvStatus::OK,
                mem_set138_status: NvStatus::OK,
                in_use_status: NvStatus::OK,
                timeout: KeplerTimeout {
                    deadline: 0x9000,
                    flags: 0,
                    object: 0,
                },
                fail_at: None,
                fail_status: NvStatus(0x51),
            }
        }

        fn push(&mut self, call: Call) -> usize {
            self.calls.push(call);
            self.calls.len() - 1
        }

        fn status_after(&self, index: usize, normal: NvStatus) -> NvStatus {
            if self.fail_at == Some(index) {
                self.fail_status
            } else {
                normal
            }
        }

        fn index_of(&self, obj: KeplerObjRef) -> u32 {
            self.indices
                .iter()
                .find(|(key, _)| *key == obj)
                .map_or(0, |(_, value)| *value)
        }

        fn dynamic_of(&self, obj: KeplerObjRef) -> bool {
            self.dynamic
                .iter()
                .find(|(key, _)| *key == obj)
                .is_none_or(|(_, value)| *value)
        }

        fn ab3_of(&self, obj: KeplerObjRef) -> bool {
            self.flag_ab3
                .iter()
                .find(|(key, _)| *key == obj)
                .is_some_and(|(_, value)| *value)
        }

        fn flag_2d8f_of(&self, obj: KeplerObjRef) -> bool {
            self.flag_2d8f
                .iter()
                .find(|(key, _)| *key == obj)
                .is_some_and(|(_, value)| *value)
        }

        fn control_of(&self, obj: KeplerObjRef) -> KeplerControlRef {
            self.controls
                .iter()
                .find(|(key, _)| *key == obj)
                .map_or(KeplerControlRef(0x100 + u32::from(obj.0)), |(_, value)| {
                    *value
                })
        }
    }

    impl KeplerChannelLifecycleBackend for Recorder {
        fn trace_marker(
            &mut self,
            _device: &KeplerDeviceState,
            a: u8,
            b: u8,
            c: u8,
            tag: KeplerTraceTag,
        ) {
            self.push(marker(a, b, c, tag));
        }

        fn trace_release(&mut self, _device: &KeplerDeviceState, flag: u8) {
            self.push(release(flag));
        }

        fn log(&mut self, module: u32, code: u32, a: u32, b: u32, c: u32) {
            assert_eq!(module, LOG_MODULE);
            self.push(log(code, a, b, c));
        }

        fn assert_fail(&mut self) {
            self.push(Call::Assert);
        }

        fn assert_status(&mut self, status: u32) {
            self.push(Call::AssertStatus(status));
        }

        fn class_capability(&mut self, class_index: u32) -> u32 {
            self.push(Call::ClassCap(class_index));
            self.class_cap
        }

        fn class_owner(&mut self, _device: &KeplerDeviceState) -> KeplerObjRef {
            self.push(Call::ClassOwner);
            self.owner
        }

        fn object_bit_index(&mut self, obj: KeplerObjRef) -> u32 {
            self.push(Call::ObjCap(obj));
            self.owner_bit_index
        }

        fn device_log_predicate(&mut self, _device: &KeplerDeviceState) -> bool {
            self.push(Call::Predicate);
            self.predicate
        }

        fn device_class_popcount(&mut self, _device: &KeplerDeviceState) -> u32 {
            self.push(Call::Popcount);
            self.popcount
        }

        fn object_for_class_bit(&mut self, bit: u32) -> KeplerObjRef {
            self.push(Call::ObjectForBit(bit));
            self.objects
                .iter()
                .find(|(key, _)| *key == bit)
                .map(|(_, value)| *value)
                .expect("test object_for_class_bit must configure every queried bit")
        }

        fn object_index(&mut self, obj: KeplerObjRef) -> u32 {
            self.push(Call::ObjectIndex(obj));
            self.index_of(obj)
        }

        fn object_dynamic_active(&mut self, obj: KeplerObjRef) -> bool {
            self.push(Call::DynamicActive(obj));
            self.dynamic_of(obj)
        }

        fn object_flag_ab3(&mut self, obj: KeplerObjRef) -> bool {
            self.push(Call::FlagAb3(obj));
            self.ab3_of(obj)
        }

        fn object_flag_2d8f(&mut self, obj: KeplerObjRef) -> bool {
            self.push(Call::Flag2d8f(obj));
            self.flag_2d8f_of(obj)
        }

        fn object_1b8(&mut self, obj: KeplerObjRef) -> u64 {
            self.push(Call::OneB8(obj));
            self.one_b8
        }

        fn object_control(&mut self, obj: KeplerObjRef) -> KeplerControlRef {
            self.push(Call::ObjectControl(obj));
            self.control_of(obj)
        }

        fn object_aux_control(&mut self, obj: KeplerObjRef) -> KeplerControlRef {
            self.push(Call::AuxControl(obj));
            self.aux_control
        }

        fn control_fe4(&mut self, control: KeplerControlRef) -> u32 {
            self.push(Call::ControlFe4(control));
            self.control_fe4
        }

        fn control_f88(&mut self, control: KeplerControlRef) -> u32 {
            self.push(Call::ControlF88(control));
            self.control_f88
        }

        fn list_lookup(&mut self, list: u32, key: u32) -> KeplerListEntry {
            self.push(Call::ListLookup(list, key));
            self.list_entry
        }

        fn list_entry_slot(&mut self, entry: KeplerListEntry, index: u32) -> u64 {
            self.push(Call::ListEntry(entry, index));
            self.list_values
                .iter()
                .find(|(key, _)| *key == index)
                .map_or(0, |(_, value)| *value)
        }

        fn hal_slot_0xc58(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            a: u32,
            b: u32,
        ) -> bool {
            self.push(Call::C58 { a, b });
            self.c58
        }

        fn hal_slot_0x930(&mut self, _control: KeplerControlRef, out: &mut u32, arg: u32) {
            self.push(Call::S930 { arg });
            *out = self.s930;
        }

        fn hal_slot_0x938(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            low: &mut u64,
            high: &mut u64,
        ) -> NvStatus {
            let index = self.push(Call::S938);
            *low = self.s938_low;
            *high = self.s938_high;
            self.status_after(index, self.s938_status)
        }

        fn hal_slot_0x330(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            channel: &mut KeplerChannelState,
        ) -> NvStatus {
            let index = self.push(Call::S330);
            let status = self.status_after(index, self.s330_status);
            if status.0 == 0 {
                if let Some(value) = self.s330_field_7f0 {
                    channel.field_7f0 = value;
                }
            }
            status
        }

        fn hal_slot_0x1a8(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            value: u64,
            arg: u32,
        ) -> NvStatus {
            let index = self.push(Call::S1a8 { value, arg });
            self.status_after(index, self.s1a8_status)
        }

        fn hal_slot_0x8a0(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            _channel: &mut KeplerChannelState,
        ) -> NvStatus {
            let index = self.push(Call::S8a0);
            self.status_after(index, self.s8a0_status)
        }

        fn hal_slot_0x988(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            _channel: &mut KeplerChannelState,
        ) -> NvStatus {
            let index = self.push(Call::S988);
            self.status_after(index, self.s988_status)
        }

        fn hal_slot_0x920(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            _channel: &mut KeplerChannelState,
            selector: u32,
        ) -> bool {
            self.push(Call::S920 { selector });
            self.s920
        }

        fn hal_slot_0xa48(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            engine: u32,
            flags_out: &mut u32,
        ) -> NvStatus {
            let index = self.push(Call::Sa48 { engine });
            *flags_out = self.sa48_flags;
            self.status_after(index, self.sa48_status)
        }

        fn hal_slot_0x7d0(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            engine: u32,
            selector: u32,
        ) -> NvStatus {
            let index = self.push(Call::S7d0 { engine, selector });
            self.status_after(index, self.s7d0_status)
        }

        fn hal_slot_0x8f8(
            &mut self,
            _control: KeplerControlRef,
            _obj: KeplerObjRef,
            _channel: &mut KeplerChannelState,
            _timeout: &KeplerTimeout,
        ) -> NvStatus {
            let index = self.push(Call::S8f8);
            self.status_after(index, self.s8f8_status)
        }

        fn channel_mem_alloc(
            &mut self,
            slot: &mut KeplerChannelMem,
            obj: KeplerObjRef,
            out50: u64,
            out58: u64,
            id: u32,
            flags_word: u64,
        ) -> NvStatus {
            let index = self.push(Call::MemAlloc {
                obj,
                out50,
                out58,
                id,
                flags: flags_word,
            });
            slot.backing = self.mem_alloc_backing;
            self.status_after(index, self.mem_alloc_status)
        }

        fn channel_mem_extend(
            &mut self,
            slot: &mut u64,
            backing: u64,
            obj: KeplerObjRef,
            offset: u32,
            size: u32,
        ) -> NvStatus {
            let old = *slot;
            let index = self.push(Call::MemExtend {
                old,
                backing,
                obj,
                offset,
                size,
            });
            self.mem_extend_calls += 1;
            let write = if self.mem_extend_calls == 2 {
                self.mem_extend_second_write.or(self.mem_extend_write)
            } else {
                self.mem_extend_write
            };
            if let Some(value) = write {
                *slot = value;
            }
            self.status_after(index, self.mem_extend_status)
        }

        fn channel_mem_get_68(&mut self, backing: u64) -> u32 {
            self.push(Call::MemGet68 { backing });
            self.mem_get68
        }

        fn channel_mem_set_6c(&mut self, backing: u64, value: u32) -> NvStatus {
            let index = self.push(Call::MemSet6c { backing, value });
            self.status_after(index, self.mem_set6c_status)
        }

        fn channel_mem_bind(&mut self, backing: u64, handle: u64) -> NvStatus {
            let index = self.push(Call::MemBind { backing, handle });
            self.status_after(index, self.mem_bind_status)
        }

        fn channel_mem_set_138(&mut self, backing: u64, value: u64) -> NvStatus {
            let index = self.push(Call::MemSet138 { backing, value });
            self.status_after(index, self.mem_set138_status)
        }

        fn channel_mem_unmap(&mut self, handle: u64) {
            self.push(Call::MemUnmap(handle));
        }

        fn channel_mem_release(&mut self, handle: u64) {
            self.push(Call::MemRelease(handle));
        }

        fn channel_in_use_core(
            &mut self,
            obj: KeplerObjRef,
            _control: KeplerControlRef,
            array: u64,
            count: u32,
            flag5: u8,
            flag6: u8,
        ) -> NvStatus {
            let index = self.push(Call::InUseCore {
                obj,
                array,
                count,
                flag5,
                flag6,
            });
            self.status_after(index, self.in_use_status)
        }

        fn init_wait_timeout(
            &mut self,
            obj: KeplerObjRef,
            timeout_ms: u32,
            flags: u32,
        ) -> KeplerTimeout {
            self.push(Call::Timeout {
                obj,
                timeout_ms,
                flags,
            });
            self.timeout
        }
    }

    fn device_ref() -> KeplerObjRef {
        KeplerObjRef(0x10)
    }

    fn control_ref() -> KeplerControlRef {
        KeplerControlRef(0x20)
    }

    fn device(class_index: u32) -> KeplerDeviceState {
        KeplerDeviceState::new(device_ref(), class_index)
    }

    fn control() -> KeplerDeviceControlState {
        KeplerDeviceControlState::new(control_ref())
    }

    #[test]
    fn constants_match_the_disassembly() {
        assert_eq!(LOG_MODULE, 0xe0d9b63);
        assert_eq!(NV000005_HANDLE, 0x136_7760);
        assert_eq!(RELEASE_SPECIAL_AD0_MASK, 0xffff_000000);
        assert_eq!(CHANNEL_IN_USE_INITIAL_STATUS, 0xffff);
        assert_eq!(RELEASE_SLOT_988_IGNORED, 0x21);
        assert_eq!(KEPLER_CLASS_MASK_BITS, 32);
        assert_eq!(KEPLER_MAX_SUBDEVICES, 8);
    }

    #[test]
    fn subdevice_arrays_match_470_layout_spacing() {
        // 470 arrays at +0x5a8/+0x5e8/+0x628 are 0x40 bytes (8 qwords) apart,
        // +0x668 follows +0x628+0x40, and +0x790 is 8 u32 (0x20) ending at
        // the +0x7b0 dword read by `_nv009627rm`.
        assert_eq!(0x5a8usize + KEPLER_MAX_SUBDEVICES * 8, 0x5e8);
        assert_eq!(0x5e8usize + KEPLER_MAX_SUBDEVICES * 8, 0x628);
        assert_eq!(0x628usize + KEPLER_MAX_SUBDEVICES * 8, 0x668);
        assert_eq!(0x790usize + KEPLER_MAX_SUBDEVICES * 4, 0x7b0);
        let channel = KeplerChannelState::new();
        assert_eq!(channel.channel_mem.len(), KEPLER_MAX_SUBDEVICES);
        assert_eq!(channel.mem_5e8.len(), KEPLER_MAX_SUBDEVICES);
        assert_eq!(channel.mem_628.len(), KEPLER_MAX_SUBDEVICES);
        assert_eq!(channel.flags_790.len(), KEPLER_MAX_SUBDEVICES);
        assert_eq!(core::mem::size_of_val(&channel.flags_790[0]), 4);
        assert_eq!(KeplerHwStateRefs::new(1).refs.len(), KEPLER_MAX_SUBDEVICES);
    }

    #[test]
    fn six_slots_are_gk104_gk106_gk107_overrides() {
        let expected = [
            (0x538u16, "_nv020206rm", "_nv003106rm"),
            (0x540u16, "_nv020216rm", "_nv003106rm"),
            (0x548u16, "_nv020715rm", "_nv003106rm"),
            (0x8c0u16, "_nv020256rm", "_nv003107rm"),
            (0x958u16, "_nv020862rm", "_nv003107rm"),
            (0x758u16, "_nv020918rm", "_nv003107rm"),
        ];
        for mask in [GK104_CHIP_MASK, GK106_CHIP_MASK, GK107_CHIP_MASK] {
            for (slot, symbol, installer) in expected {
                let mut found = false;
                for entry in find_chip_override_slots(slot, mask) {
                    if entry.symbol == symbol
                        && entry.installer == installer
                        && entry.chip_bits & mask == mask
                    {
                        found = true;
                    }
                }
                assert!(found);
            }
        }
        // GK110's slot 0x960 is a different operation and is never selected for GK104.
        let gk110_body = "_nv020861rm";
        assert!(!find_chip_override_slots(0x960, GK104_CHIP_MASK)
            .any(|entry| entry.symbol == gk110_body));
    }

    #[test]
    fn alloc_mem_normal_path_exact_sequence_and_state() {
        let dev = device(5);
        let ctl = KeplerDeviceControlState {
            reference: control_ref(),
            field_fd4: 0x99,
            field_fd8: 0x1_2345_6789,
            flag_fe0: 1,
        };
        let mut channel = KeplerChannelState::new();
        channel.engine_object = Some(KeplerObjRef(0x11));
        channel.field_594 = 3;
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.log_2f8 = KeplerLogChain {
            value_10: 0xaa,
            value_140: 0xbb,
        };

        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.popcount = 1;
        rec.one_b8 = 0x1b8;
        rec.s930 = 0x111;
        rec.s938_low = 0xaaaa;
        rec.s938_high = 0xbbbb;
        rec.mem_alloc_backing = 0x3000;
        rec.mem_get68 = 1;
        rec.flag_2d8f = vec![(KeplerObjRef(0x12), true)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), true)];
        rec.mem_extend_write = Some(0x4000);
        rec.list_values = vec![(0, 0x5555)];

        let status =
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0x1000_0020, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);

        let expected = vec![
            Call::C58 { a: 2, b: 1 },
            Call::S930 { arg: 0 },
            Call::Popcount,
            Call::S938,
            Call::OneB8(KeplerObjRef(0x11)),
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ClassOwner,
            release(0),
            Call::ObjectControl(KeplerObjRef(0x12)),
            Call::AuxControl(KeplerObjRef(0x12)),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::MemAlloc {
                obj: KeplerObjRef(0x12),
                out50: 0xaaaa,
                out58: 0xbbbb,
                id: 0x99,
                flags: 0x0000_0010_0200_0080,
            },
            Call::MemGet68 { backing: 0x3000 },
            Call::Flag2d8f(KeplerObjRef(0x12)),
            Call::MemSet6c {
                backing: 0x3000,
                value: 0,
            },
            Call::MemSet138 {
                backing: 0x3000,
                value: 0x1b8,
            },
            Call::MemBind {
                backing: 0x3000,
                handle: 0x1_2345_6789,
            },
            Call::S1a8 {
                value: 0x3000,
                arg: 0,
            },
            Call::MemExtend {
                old: 0,
                backing: 0x3000,
                obj: KeplerObjRef(0x12),
                offset: 0,
                size: 0x200,
            },
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::ControlF88(KeplerControlRef(0x112)),
            Call::ListLookup(0, 0),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::S930 { arg: 0 },
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::ListEntry(KeplerListEntry(0x77), 0),
            Call::MemExtend {
                old: 0,
                backing: 0x5555,
                obj: KeplerObjRef(0x12),
                offset: 0x333,
                size: 0x111,
            },
            Call::S8a0,
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
        ];
        assert_eq!(rec.calls, expected);
        assert_eq!(channel.channel_mem[0].unwrap().backing, 0x3000);
        assert_eq!(channel.channel_mem[0].unwrap().mapping, 0x4000);
        assert_eq!(channel.mem_628[0], 0x4000);
    }

    #[test]
    fn alloc_mem_sentinel_class_uses_default_handle_and_skips_filter() {
        let dev = device(0x20);
        let ctl = KeplerDeviceControlState {
            reference: control_ref(),
            field_fd4: 0x99,
            field_fd8: 0x1_2345_6789,
            flag_fe0: 0,
        };
        let mut channel = KeplerChannelState::new();
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.flag_668 = true;

        let mut rec = Recorder::new();
        rec.popcount = 2;
        rec.mem_alloc_backing = 0x3000;

        let status = fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);

        let expected = vec![
            Call::C58 { a: 0, b: 0 },
            Call::S930 { arg: 0 },
            Call::Popcount,
            Call::S938,
            marker(0, 1, 1, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
            Call::AuxControl(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::MemAlloc {
                obj: device_ref(),
                out50: 0,
                out58: 0,
                id: 1,
                flags: 0x0200_0000,
            },
            Call::MemGet68 { backing: 0x3000 },
            Call::MemBind {
                backing: 0x3000,
                handle: NV000005_HANDLE,
            },
            Call::S1a8 {
                value: 0x3000,
                arg: 0,
            },
            Call::MemExtend {
                old: 0,
                backing: 0x3000,
                obj: device_ref(),
                offset: 0,
                size: 0x200,
            },
            Call::S8a0,
            marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
        ];
        assert_eq!(rec.calls, expected);
    }

    #[test]
    fn alloc_mem_flag_e3a_and_popcount_select_defaults() {
        let mut dev = device(0x20);
        dev.flag_e3a = true;
        let mut channel = KeplerChannelState::new();
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.flag_668 = true;
        let mut rec = Recorder::new();
        rec.popcount = 1;
        let status =
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &control(), 0, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);
        let alloc = rec
            .calls
            .iter()
            .find(|call| matches!(call, Call::MemAlloc { .. }))
            .unwrap();
        assert_eq!(
            *alloc,
            Call::MemAlloc {
                obj: device_ref(),
                out50: 0,
                out58: 0,
                id: 1,
                flags: 0x0200_0000,
            }
        );
    }

    #[test]
    fn alloc_mem_filter_skips_inactive_then_processes_next_object() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_668 = true;
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.channel_mem[1] = Some(KeplerChannelMem::zeroed());
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0; // mask = 0x10 (bit 4)
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), true)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        rec.indices = vec![(KeplerObjRef(0x13), 1)];
        let status = fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);
        assert!(rec.calls.contains(&Call::DynamicActive(KeplerObjRef(0x12))));
        assert!(rec.calls.contains(&Call::FlagAb3(KeplerObjRef(0x12))));
        assert!(rec.calls.contains(&Call::ObjectForBit(4)));
        assert!(rec.calls.contains(&Call::ObjectControl(KeplerObjRef(0x13))));
        assert_eq!(
            rec.calls
                .iter()
                .filter(|call| matches!(call, Call::MemAlloc { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn alloc_mem_null_and_flags_errors() {
        let dev = device(5);
        let ctl = control();
        let mut rec = Recorder::new();
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, None),
            NvStatus::INVALID_ARGUMENT
        );
        assert_eq!(rec.calls, vec![log(0x0b120000, 0, 0, 0), Call::Assert]);

        let mut channel = KeplerChannelState::new();
        let mut rec = Recorder::new();
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 2, Some(&mut channel)),
            NvStatus::INVALID_ARGUMENT
        );
        assert_eq!(rec.calls, vec![log(0x0b170000, 0, 0, 0), Call::Assert]);
    }

    #[test]
    fn alloc_mem_c58_false_and_slot_938_error() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        let mut rec = Recorder::new();
        rec.c58 = false;
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus::INVALID_ARGUMENT
        );
        assert_eq!(rec.calls, vec![Call::C58 { a: 0, b: 0 }]);

        let mut rec = Recorder::new();
        rec.s938_status = NvStatus(0x51);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x51)
        );
        assert_eq!(
            rec.calls,
            vec![
                Call::C58 { a: 0, b: 0 },
                Call::S930 { arg: 0 },
                Call::Popcount,
                Call::S938,
                log(0x0b4e0000, 0, 0, 0),
                log(0x0bd10000, 0, 0, 0),
            ]
        );
    }

    fn alloc_single_object(
        loop_mode: bool,
    ) -> (
        Recorder,
        KeplerDeviceState,
        KeplerDeviceControlState,
        KeplerChannelState,
    ) {
        let mut dev = device(5);
        dev.class_index = if loop_mode { 5 } else { 0x20 };
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.flag_668 = true;
        channel.log_2f8 = KeplerLogChain {
            value_10: 0xaa,
            value_140: 0xbb,
        };
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = loop_mode;
        rec.indices = vec![(KeplerObjRef(0x12), 0)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), true)];
        if loop_mode {
            // obj starts at class owner 0x12; mask is zero, loop_mode 1.
        } else {
            rec.indices = vec![(device_ref(), 0)];
        }
        (rec, dev, ctl, channel)
    }

    #[test]
    fn alloc_mem_mem_alloc_error_cleans_up_with_loop_mode_one() {
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(true);
        rec.mem_alloc_status = NvStatus(0x56);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x56)
        );
        let expected_tail = vec![
            Call::MemAlloc {
                obj: KeplerObjRef(0x12),
                out50: 0,
                out58: 0,
                id: 0,
                flags: 0x0200_0000,
            },
            log(0x0b710000, 0, 0, 0),
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
            log(0x0bc70000, 0, 0, 0),
            log(0x0bd10000, 0, 0, 0),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );
    }

    #[test]
    fn alloc_mem_set138_error_skips_cleanup_logs() {
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(true);
        channel.engine_object = Some(KeplerObjRef(0x11));
        rec.one_b8 = 0x1b8;
        rec.mem_set138_status = NvStatus(0x65);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x65)
        );
        let expected_tail = vec![
            Call::MemSet138 {
                backing: 0x3000,
                value: 0x1b8,
            },
            log(0x0b7d1000, 0x65, 0, 0),
            Call::AssertStatus(0x65),
            log(0x0bd10000, 0, 0, 0),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );
    }

    #[test]
    fn alloc_mem_bind_error_cleans_up_with_loop_mode_zero() {
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(false);
        rec.mem_bind_status = NvStatus(0x1f);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x1f)
        );
        let expected_tail = vec![
            Call::MemBind {
                backing: 0x3000,
                handle: 0,
            },
            log(0x0b901100, 0xbb, 0xaa, 0),
            marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
            log(0x0bc70000, 0, 0, 0),
            log(0x0bd10000, 0, 0, 0),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );
    }

    #[test]
    fn alloc_mem_remaining_failure_paths_are_exact() {
        // slot 0x1a8 failure: log 0xb870000, assert, cleanup.
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(false);
        rec.s1a8_status = NvStatus(0x21);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x21)
        );
        let expected_tail = vec![
            Call::S1a8 {
                value: 0x3000,
                arg: 0,
            },
            log(0x0b870000, 0, 0, 0),
            Call::Assert,
            marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
            log(0x0bc70000, 0, 0, 0),
            log(0x0bd10000, 0, 0, 0),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );

        // First extend failure.
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(false);
        rec.mem_extend_write = Some(0x4000);
        rec.mem_extend_status = NvStatus(0x51);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x51)
        );
        assert_eq!(
            &rec.calls[rec.calls.len() - 6..],
            &[
                Call::MemExtend {
                    old: 0,
                    backing: 0x3000,
                    obj: device_ref(),
                    offset: 0,
                    size: 0x200,
                },
                log(0x0b9a0000, 0, 0, 0),
                marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
                Call::ObjectControl(device_ref()),
                log(0x0bc70000, 0, 0, 0),
                log(0x0bd10000, 0, 0, 0),
            ]
        );

        // slot 0x8a0 failure.
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(false);
        rec.mem_extend_write = Some(0x4000);
        rec.s8a0_status = NvStatus(0x56);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x56)
        );
        assert_eq!(
            &rec.calls[rec.calls.len() - 6..],
            &[
                Call::S8a0,
                log(0x0bb00000, 0, 0, 0),
                marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
                Call::ObjectControl(device_ref()),
                log(0x0bc70000, 0, 0, 0),
                log(0x0bd10000, 0, 0, 0),
            ]
        );
    }

    #[test]
    fn alloc_mem_channel_slot_null_and_mem_628_dirty_paths() {
        // Channel slot null: log 0xb671100, then success cleanup (release only for loop_mode 1).
        let (mut rec, dev, ctl, mut channel) = alloc_single_object(true);
        channel.channel_mem[0] = None;
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus::OK
        );
        let expected_tail = vec![
            log(0x0b671100, 0xbb, 0xaa, 0),
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );

        // Dirty +0x628 slot: log 0xba10000 and assert, then continue through both extends.
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_668 = false;
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.mem_628[0] = 0x7777;
        channel.field_594 = 3;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.s930 = 0x111;
        rec.list_values = vec![(0, 0x5555)];
        rec.mem_extend_write = Some(0x4000);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus::OK
        );
        assert!(rec.calls.contains(&log(0x0ba10000, 0, 0, 0)));
        assert!(rec
            .calls
            .windows(2)
            .any(|pair| pair == [log(0x0ba10000, 0, 0, 0), Call::Assert]));
        assert_eq!(channel.mem_628[0], 0x4000);
    }

    #[test]
    fn destroy_mem_normal_path_exact_sequence_and_state() {
        let dev = device(5);
        let mut channel = KeplerChannelState::new();
        channel.channel_mem[0] = Some(KeplerChannelMem {
            backing: 0xb1,
            mapping: 0xb2,
        });
        channel.mem_628[0] = 0xb3;
        channel.mem_5e8[0] = 0xb4;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.indices = vec![(KeplerObjRef(0x12), 0)];
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        let expected = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoReleaseChannel),
            Call::ClassOwner,
            release(0),
            Call::ObjectControl(KeplerObjRef(0x12)),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::MemUnmap(0xb3),
            Call::MemRelease(0xb3),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::MemUnmap(0xb2),
            Call::MemRelease(0xb2),
            Call::MemUnmap(0xb1),
            Call::MemRelease(0xb1),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::MemRelease(0xb4),
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoReleaseChannel),
        ];
        assert_eq!(rec.calls, expected);
        assert_eq!(channel.mem_628[0], 0);
        assert_eq!(channel.mem_5e8[0], 0);
        let slot = channel.channel_mem[0].unwrap();
        assert_eq!(slot.backing, 0);
        assert_eq!(slot.mapping, 0);
    }

    #[test]
    fn destroy_mem_sentinel_path_and_null_channel() {
        let dev = device(0x20);
        let mut channel = KeplerChannelState::new();
        channel.flag_668 = true;
        channel.mem_5e8[0] = 0xb4;
        let mut rec = Recorder::new();
        rec.indices = vec![(device_ref(), 0)];
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        let expected = vec![
            marker(0, 1, 1, KeplerTraceTag::FifoReleaseChannel),
            Call::ObjectControl(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::MemRelease(0xb4),
            marker(0, 1, 0, KeplerTraceTag::FifoReleaseChannel),
        ];
        assert_eq!(rec.calls, expected);
        assert_eq!(channel.mem_5e8[0], 0);

        let mut rec = Recorder::new();
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, None);
        assert_eq!(rec.calls, vec![log(0x0c060000, 0, 0, 0), Call::Assert]);
    }

    #[test]
    fn destroy_mem_filter_skips_inactive_object() {
        let dev = device(5);
        let mut channel = KeplerChannelState::new();
        channel.mem_628[0] = 0xb3;
        channel.flag_668 = true;
        channel.mem_5e8[0] = 0xb4;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0;
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        assert_eq!(channel.mem_5e8[0], 0xb4);
        assert_eq!(
            rec.calls,
            vec![
                Call::ClassCap(5),
                Call::ClassOwner,
                Call::ObjCap(KeplerObjRef(0x12)),
                Call::Predicate,
                marker(1, 1, 1, KeplerTraceTag::FifoReleaseChannel),
                Call::ClassOwner,
                release(0),
                Call::DynamicActive(KeplerObjRef(0x12)),
                Call::FlagAb3(KeplerObjRef(0x12)),
                Call::ObjectForBit(4),
                Call::DynamicActive(KeplerObjRef(0x13)),
                Call::FlagAb3(KeplerObjRef(0x13)),
                release(1),
                marker(1, 1, 0, KeplerTraceTag::FifoReleaseChannel),
            ]
        );
    }

    #[test]
    fn release_channel_special_probe_log_and_slot_988_status() {
        let dev = device(0x20);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_504 = 1;
        channel.field_508 = 0x55aa;
        channel.flags_790[0] = 4;
        channel.log_390 = KeplerLogChain {
            value_10: 0x77,
            value_140: 0x88,
        };
        let mut rec = Recorder::new();
        rec.s920 = true;
        rec.s988_status = NvStatus(0x33);
        let status = fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel);
        assert_eq!(status, NvStatus(0x33));
        let expected = vec![
            Call::S920 { selector: 1 },
            log(0x0cca1100, 0x77, 0x55aa, 0),
            marker(1, 1, 1, KeplerTraceTag::FifoCommitEngineContext),
            Call::ObjectControl(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::S988,
            log(0x0ce41110, 0x55aa, 0x55aa, 0x33),
            marker(1, 1, 0, KeplerTraceTag::FifoCommitEngineContext),
        ];
        assert_eq!(rec.calls, expected);
    }

    #[test]
    fn release_channel_three_selectors_and_ignored_988_status() {
        let dev = device(0x20);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_504 = 1;
        channel.flags_790[0] = 4;
        let mut rec = Recorder::new();
        rec.s920 = false;
        rec.s988_status = NvStatus(0x21);
        let status = fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel);
        assert_eq!(status, NvStatus(0x21));
        assert_eq!(
            &rec.calls[..3],
            &[
                Call::S920 { selector: 1 },
                Call::S920 { selector: 2 },
                Call::S920 { selector: 4 },
            ]
        );
        // 0x21 is skipped without a log line.
        assert!(rec.calls.contains(&Call::S988));
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::Log { code, .. } if *code == 0x0ce41110)));
    }

    #[test]
    fn release_channel_special_probe_skip_guards() {
        for mutate in [
            (|d: &mut KeplerDeviceState| d.field_ad0 = RELEASE_SPECIAL_AD0_MASK),
            (|d: &mut KeplerDeviceState| d.field_ad0 = 1u64 << 40),
            (|d: &mut KeplerDeviceState| d.flag_afe = true),
        ] {
            let mut dev = device(0x20);
            mutate(&mut dev);
            let ctl = control();
            let mut channel = KeplerChannelState::new();
            channel.flag_504 = 1;
            let mut rec = Recorder::new();
            rec.s920 = true;
            let _ = fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel);
            assert!(!rec
                .calls
                .iter()
                .any(|call| matches!(call, Call::S920 { .. })));
        }
        // flag_504 != 1 also skips the probes.
        let dev = device(0x20);
        let mut channel = KeplerChannelState::new();
        channel.flag_504 = 2;
        let mut rec = Recorder::new();
        rec.s920 = true;
        let _ = fifo_release_channel_gk104(&mut rec, &dev, &control(), &mut channel);
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::S920 { .. })));
    }

    #[test]
    fn release_channel_derives_ad5_byte_from_ad0_qword() {
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_504 = 1;
        // Byte +0xad5 is bits 40..47: value 0xff << 40 must skip the probes
        // even though the masked byte range 24..39 is clear.
        let mut with_ad5 = device(0x20);
        with_ad5.field_ad0 = 0xff_u64 << 40;
        assert_eq!(with_ad5.byte_ad5(), 0xff);
        let mut rec = Recorder::new();
        rec.s920 = true;
        let _ = fifo_release_channel_gk104(&mut rec, &with_ad5, &ctl, &mut channel);
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::S920 { .. })));

        // Byte +0xad6 is not tested by 470; probes still run.
        let mut with_ad6 = device(0x20);
        with_ad6.field_ad0 = 0xff_u64 << 48;
        assert_eq!(with_ad6.byte_ad5(), 0);
        let mut rec = Recorder::new();
        rec.s920 = true;
        let _ = fifo_release_channel_gk104(&mut rec, &with_ad6, &ctl, &mut channel);
        assert_eq!(rec.calls[0], Call::S920 { selector: 1 });
    }

    #[test]
    fn release_channel_non_sentinel_returns_class_cap_until_slot_calls() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = false;
        rec.indices = vec![(device_ref(), 0)];
        let status = fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel);
        assert_eq!(status, NvStatus(0x10));
        let expected = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoCommitEngineContext),
            Call::ClassOwner,
            release(0),
            Call::ObjectControl(KeplerObjRef(0x12)),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            marker(1, 1, 0, KeplerTraceTag::FifoCommitEngineContext),
        ];
        assert_eq!(rec.calls, expected);
        assert_eq!(channel.flags_790[0], 0);

        // Slot 0x988 success also overwrites the initial status with zero.
        let mut channel = KeplerChannelState::new();
        channel.flags_790[0] = 4;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.indices = vec![(KeplerObjRef(0x12), 0)];
        rec.s988_status = NvStatus::OK;
        assert_eq!(
            fifo_release_channel_gk104(&mut rec, &device(5), &ctl, &mut channel),
            NvStatus::OK
        );
        assert!(rec.calls.contains(&Call::S988));
        assert_eq!(
            &rec.calls[rec.calls.len() - 2..],
            [
                release(1),
                marker(1, 1, 0, KeplerTraceTag::FifoCommitEngineContext),
            ]
        );
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::Log { code, .. } if *code == 0x0ce41110)));
    }

    #[test]
    fn hw_state_alloc_normal_paths_and_reference_counts() {
        // Sentinel class path with caller-provided references.
        let dev = device(0x20);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        let mut refs = KeplerHwStateRefs::new(0xabc);
        refs.refs[0].refcount = 0x10;
        let mut rec = Recorder::new();
        rec.indices = vec![(device_ref(), 0)];
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, Some(&mut refs)),
            NvStatus::OK
        );
        assert_eq!(channel.field_7f0, 0xabc);
        assert_eq!(refs.refs[0].refcount, 0x11);
        assert_eq!(
            rec.calls,
            vec![
                marker(0, 1, 1, KeplerTraceTag::FifoChannelAllocMem),
                Call::ObjectIndex(device_ref()),
                marker(0, 1, 0, KeplerTraceTag::FifoChannelAllocMem),
            ]
        );

        // Non-sentinel predicate path processes the owner object and releases.
        let dev = device(5);
        let mut channel = KeplerChannelState::new();
        let mut refs = KeplerHwStateRefs::new(0xdef);
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.indices = vec![(KeplerObjRef(0x12), 1)];
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, Some(&mut refs)),
            NvStatus::OK
        );
        assert_eq!(channel.field_7f0, 0xdef);
        assert_eq!(refs.refs[1].refcount, 1);
        let expected = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoChannelAllocMem),
            Call::ClassOwner,
            release(0),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoChannelAllocMem),
        ];
        assert_eq!(rec.calls, expected);
    }

    #[test]
    fn hw_state_alloc_absent_state_calls_slot_330_and_handles_errors() {
        let dev = device(0x20);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.field_7f0 = 0x55;
        let mut rec = Recorder::new();
        rec.s330_status = NvStatus(0x51);
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, None),
            NvStatus(0x51)
        );
        assert_eq!(channel.field_7f0, 0);
        assert_eq!(rec.calls, vec![Call::S330]);

        let mut rec = Recorder::new();
        rec.s330_field_7f0 = Some(0x999);
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, None),
            NvStatus::OK
        );
        assert_eq!(channel.field_7f0, 0x999);
        assert_eq!(
            rec.calls,
            vec![
                Call::S330,
                marker(0, 1, 1, KeplerTraceTag::FifoChannelAllocMem),
                marker(0, 1, 0, KeplerTraceTag::FifoChannelAllocMem),
            ]
        );
    }

    #[test]
    fn hw_state_alloc_filter_and_multiple_objects() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        let mut refs = KeplerHwStateRefs::new(0xabc);
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0; // mask 0x10, bit 4
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), true)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        rec.indices = vec![(KeplerObjRef(0x13), 2)];
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, Some(&mut refs)),
            NvStatus::OK
        );
        assert_eq!(refs.refs[2].refcount, 1);
        assert_eq!(refs.refs[0].refcount, 0);
        assert!(rec.calls.contains(&Call::ObjectForBit(4)));
    }

    #[test]
    fn set_channel_in_use_arguments_status_and_two_object_calls() {
        let dev = device(0x20);
        let mut rec = Recorder::new();
        rec.in_use_status = NvStatus(0x33);
        let status = fifo_set_channel_in_use_gk104(&mut rec, &dev, 0xdead_beef, 0, 0x5a, 0xa5);
        assert_eq!(status, NvStatus(0x33));
        let expected = vec![
            marker(0, 0, 1, KeplerTraceTag::Space),
            Call::ObjectControl(device_ref()),
            Call::InUseCore {
                obj: device_ref(),
                array: 0xdead_beef,
                count: 0,
                flag5: 0x5a,
                flag6: 0xa5,
            },
            marker(0, 0, 0, KeplerTraceTag::Space),
            Call::ObjectControl(device_ref()),
        ];
        assert_eq!(rec.calls, expected);
    }

    #[test]
    fn set_channel_in_use_non_sentinel_loop_filter_and_failure() {
        let dev = device(5);
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0; // mask 0x10 -> bit 4
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), true)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        let status = fifo_set_channel_in_use_gk104(&mut rec, &dev, 0x1234, 7, 1, 2);
        assert_eq!(status, NvStatus::OK);
        assert!(rec.calls.contains(&Call::DynamicActive(KeplerObjRef(0x12))));
        assert!(rec.calls.contains(&Call::ObjectForBit(4)));
        assert!(rec.calls.contains(&Call::InUseCore {
            obj: KeplerObjRef(0x13),
            array: 0x1234,
            count: 7,
            flag5: 1,
            flag6: 2,
        }));
        assert_eq!(
            rec.calls[rec.calls.len() - 3..],
            [
                release(1),
                marker(1, 0, 0, KeplerTraceTag::Space),
                Call::ObjectControl(device_ref()),
            ]
        );

        // Nonzero core status with loop_mode 1 releases before the final marker.
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4;
        rec.predicate = true;
        rec.in_use_status = NvStatus(0x1f);
        let status = fifo_set_channel_in_use_gk104(&mut rec, &dev, 0, 1, 3, 4);
        assert_eq!(status, NvStatus(0x1f));
        assert_eq!(
            &rec.calls[rec.calls.len() - 4..],
            &[
                Call::InUseCore {
                    obj: KeplerObjRef(0x12),
                    array: 0,
                    count: 1,
                    flag5: 3,
                    flag6: 4,
                },
                release(1),
                marker(1, 0, 0, KeplerTraceTag::Space),
                Call::ObjectControl(device_ref()),
            ]
        );
    }

    #[test]
    fn unpark_normal_path_orders_timeout_and_slots() {
        let dev = device(0x20);
        let mut channel = KeplerChannelState::new();
        channel.field_508 = 0x44;
        let mut rec = Recorder::new();
        rec.sa48_flags = 0x77;
        rec.control_fe4 = 2500;
        rec.s920 = true;
        let status = fifo_unpark_channel_from_engine_gk104(&mut rec, &dev, 3, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);
        let expected = vec![
            marker(0, 0, 1, KeplerTraceTag::RecognizedAccessType),
            Call::ObjectControl(device_ref()),
            Call::Sa48 { engine: 3 },
            Call::ControlFe4(KeplerControlRef(0x110)),
            Call::Timeout {
                obj: device_ref(),
                timeout_ms: 2500,
                flags: 0,
            },
            Call::S7d0 {
                engine: 3,
                selector: 1,
            },
            Call::S920 { selector: 2 },
            log(0x17a81100, 0x44, 0x77, 0),
            Call::S8f8,
            Call::S7d0 {
                engine: 3,
                selector: 0,
            },
            marker(0, 0, 0, KeplerTraceTag::RecognizedAccessType),
        ];
        assert_eq!(rec.calls, expected);
    }

    #[test]
    fn unpark_error_paths_and_null_channel() {
        // slot 0xa48 failure.
        let dev = device(0x20);
        let mut channel = KeplerChannelState::new();
        let mut rec = Recorder::new();
        rec.sa48_status = NvStatus(0x56);
        assert_eq!(
            fifo_unpark_channel_from_engine_gk104(&mut rec, &dev, 0, Some(&mut channel)),
            NvStatus(0x56)
        );
        assert_eq!(
            rec.calls,
            vec![
                marker(0, 0, 1, KeplerTraceTag::RecognizedAccessType),
                Call::ObjectControl(device_ref()),
                Call::Sa48 { engine: 0 },
                log(0x17931000, 0x56, 0, 0),
                Call::AssertStatus(0x56),
                marker(0, 0, 0, KeplerTraceTag::RecognizedAccessType),
            ]
        );

        // Null channel after slot 0xa48 succeeds -> 0x1f.
        let mut rec = Recorder::new();
        assert_eq!(
            fifo_unpark_channel_from_engine_gk104(&mut rec, &dev, 0xffff_ffff, None),
            NvStatus::INVALID_ARGUMENT
        );
        assert_eq!(
            rec.calls,
            vec![
                marker(0, 0, 1, KeplerTraceTag::RecognizedAccessType),
                Call::ObjectControl(device_ref()),
                Call::Sa48 {
                    engine: 0xffff_ffff,
                },
                log(0x17950000, 0, 0, 0),
                Call::Assert,
                marker(0, 0, 0, KeplerTraceTag::RecognizedAccessType),
            ]
        );

        // slot 0x8f8 failure still calls the trailing slot 0x7d0.
        let mut rec = Recorder::new();
        rec.s8f8_status = NvStatus(0x65);
        let mut channel = KeplerChannelState::new();
        assert_eq!(
            fifo_unpark_channel_from_engine_gk104(&mut rec, &dev, 1, Some(&mut channel)),
            NvStatus(0x65)
        );
        assert_eq!(
            &rec.calls[rec.calls.len() - 5..],
            &[
                Call::S7d0 {
                    engine: 1,
                    selector: 1,
                },
                Call::S920 { selector: 2 },
                Call::S8f8,
                Call::S7d0 {
                    engine: 1,
                    selector: 0,
                },
                marker(0, 0, 0, KeplerTraceTag::RecognizedAccessType),
            ]
        );
    }

    #[test]
    fn unpark_non_sentinel_loop_filter_release_and_second_object() {
        let dev = device(5);
        let mut channel = KeplerChannelState::new();
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0; // mask 0x10, bit 4
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), true)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        let status = fifo_unpark_channel_from_engine_gk104(&mut rec, &dev, 2, Some(&mut channel));
        assert_eq!(status, NvStatus::OK);
        let expected_prefix = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 0, 1, KeplerTraceTag::RecognizedAccessType),
            Call::ClassOwner,
            release(0),
            Call::DynamicActive(KeplerObjRef(0x12)),
            Call::FlagAb3(KeplerObjRef(0x12)),
            Call::ObjectForBit(4),
        ];
        assert_eq!(
            &rec.calls[..expected_prefix.len()],
            expected_prefix.as_slice()
        );
        assert!(rec.calls.contains(&Call::ObjectControl(KeplerObjRef(0x13))));
        assert_eq!(
            rec.calls[rec.calls.len() - 2..],
            [
                release(1),
                marker(1, 0, 0, KeplerTraceTag::RecognizedAccessType),
            ]
        );
    }

    #[test]
    fn release_channel_predicate_false_walks_owner_and_continues_mask() {
        // Reviewer scenario: predicate false, owner index 1 with flag clear,
        // device index 0 with flag 4 set. 470 walks the owner and skips 0x988.
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flags_790[0] = 4;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0; // mask = 0x10 (bit 4)
        rec.predicate = false;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.indices = vec![
            (device_ref(), 0),
            (KeplerObjRef(0x12), 1),
            (KeplerObjRef(0x13), 7),
        ];
        assert_eq!(
            fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel),
            NvStatus(0x10)
        );
        let expected = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoCommitEngineContext),
            Call::ClassOwner,
            release(0),
            Call::DynamicActive(KeplerObjRef(0x12)),
            Call::ObjectControl(KeplerObjRef(0x12)),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::ObjectForBit(4),
            Call::DynamicActive(KeplerObjRef(0x13)),
            Call::ObjectControl(KeplerObjRef(0x13)),
            Call::ObjectIndex(KeplerObjRef(0x13)),
            marker(1, 1, 0, KeplerTraceTag::FifoCommitEngineContext),
        ];
        assert_eq!(rec.calls, expected);
        assert!(!rec.calls.contains(&Call::S988));
        assert!(!rec.calls.contains(&Call::ObjectIndex(device_ref())));
        assert!(!rec.calls.contains(&release(1)));

        // Predicate false still advances the mask walk to the next class bit.
        let mut channel = KeplerChannelState::new();
        channel.flags_790[0] = 4;
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0;
        rec.predicate = false;
        rec.objects = vec![(4, device_ref())];
        rec.indices = vec![(device_ref(), 0), (KeplerObjRef(0x12), 1)];
        rec.s988_status = NvStatus(0x21);
        assert_eq!(
            fifo_release_channel_gk104(&mut rec, &dev, &ctl, &mut channel),
            NvStatus(0x21)
        );
        assert!(rec.calls.contains(&Call::ObjectForBit(4)));
        assert!(rec.calls.contains(&Call::S988));
        assert!(rec.calls.contains(&Call::ObjectControl(device_ref())));
        assert!(rec.calls.contains(&Call::ObjectIndex(device_ref())));
        assert!(!rec.calls.contains(&release(1)));
        assert_eq!(
            rec.calls[rec.calls.len() - 1],
            marker(1, 1, 0, KeplerTraceTag::FifoCommitEngineContext)
        );
    }

    #[test]
    fn alloc_mem_second_extend_failure_is_exact_and_skips_slot_8a0() {
        let dev = device(0x20);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.field_594 = 3;
        let mut rec = Recorder::new();
        rec.indices = vec![(device_ref(), 0)];
        rec.s930 = 0x111;
        rec.list_values = vec![(0, 0x5555)];
        rec.mem_extend_write = Some(0x4000);
        rec.mem_extend_second_write = Some(0x5000);
        rec.fail_at = Some(20);
        rec.fail_status = NvStatus(0x51);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus(0x51)
        );
        assert_eq!(rec.calls.len(), 26);
        let expected_tail = vec![
            Call::MemExtend {
                old: 0,
                backing: 0x5555,
                obj: device_ref(),
                offset: 0x333,
                size: 0x111,
            },
            log(0x0ba80000, 0, 0, 0),
            marker(0, 1, 0, KeplerTraceTag::FifoChannelDestroyMem),
            Call::ObjectControl(device_ref()),
            log(0x0bc70000, 0, 0, 0),
            log(0x0bd10000, 0, 0, 0),
        ];
        assert_eq!(
            &rec.calls[rec.calls.len() - expected_tail.len()..],
            expected_tail.as_slice()
        );
        assert!(!rec.calls.contains(&Call::S8a0));
        assert_eq!(channel.mem_628[0], 0x5000);
        assert_eq!(channel.channel_mem[0].unwrap().mapping, 0x4000);
        assert_eq!(channel.channel_mem[0].unwrap().backing, 0x3000);

        // Explicit teardown releases each surviving resource exactly once.
        rec.fail_at = None;
        let before_teardown = rec.calls.len();
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        let expected_teardown = vec![
            marker(0, 1, 1, KeplerTraceTag::FifoReleaseChannel),
            Call::ObjectControl(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::MemUnmap(0x5000),
            Call::MemRelease(0x5000),
            Call::ObjectIndex(device_ref()),
            Call::MemUnmap(0x4000),
            Call::MemRelease(0x4000),
            Call::MemUnmap(0x3000),
            Call::MemRelease(0x3000),
            Call::ObjectIndex(device_ref()),
            marker(0, 1, 0, KeplerTraceTag::FifoReleaseChannel),
        ];
        assert_eq!(&rec.calls[before_teardown..], expected_teardown.as_slice());
        assert_eq!(channel.mem_628[0], 0);
        let slot = channel.channel_mem[0].unwrap();
        assert_eq!(slot.mapping, 0);
        assert_eq!(slot.backing, 0);
        assert_eq!(channel.mem_5e8[0], 0);
    }

    #[test]
    fn destroy_narrowed_predicate_skips_owner_slot_until_scope_restored() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        channel.flag_668 = true;
        channel.channel_mem[0] = Some(KeplerChannelMem::zeroed());
        channel.channel_mem[1] = Some(KeplerChannelMem::zeroed());
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 4; // mask = 0
        rec.predicate = true;
        rec.indices = vec![(device_ref(), 0), (KeplerObjRef(0x12), 1)];
        rec.mem_alloc_backing = 0x3000;
        rec.mem_extend_write = Some(0x4000);
        assert_eq!(
            fifo_channel_alloc_mem_gk104(&mut rec, &dev, &ctl, 0, Some(&mut channel)),
            NvStatus::OK
        );
        let slot = channel.channel_mem[1].unwrap();
        assert_eq!(slot.backing, 0x3000);
        assert_eq!(slot.mapping, 0x4000);
        assert_eq!(channel.channel_mem[0].unwrap().backing, 0);
        assert_eq!(channel.channel_mem[0].unwrap().mapping, 0);

        // Predicate false at teardown visits only device.object (index 0);
        // the owner slot (index 1) keeps its live handles.
        rec.calls.clear();
        rec.predicate = false;
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        let expected_narrow = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(0, 1, 1, KeplerTraceTag::FifoReleaseChannel),
            Call::ObjectControl(device_ref()),
            Call::ObjectIndex(device_ref()),
            Call::ObjectIndex(device_ref()),
            marker(0, 1, 0, KeplerTraceTag::FifoReleaseChannel),
        ];
        assert_eq!(rec.calls, expected_narrow);
        let slot = channel.channel_mem[1].unwrap();
        assert_eq!(slot.backing, 0x3000);
        assert_eq!(slot.mapping, 0x4000);

        // Repeating destroy under the same narrower view still skips it.
        rec.calls.clear();
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::MemUnmap(_) | Call::MemRelease(_))));
        let slot = channel.channel_mem[1].unwrap();
        assert_eq!(slot.backing, 0x3000);
        assert_eq!(slot.mapping, 0x4000);

        // Restoring the allocation-time predicate walks the class owner and
        // releases both surviving handles once.
        rec.calls.clear();
        rec.predicate = true;
        fifo_channel_destroy_mem_gk104(&mut rec, &dev, Some(&mut channel));
        let expected_full = vec![
            Call::ClassCap(5),
            Call::ClassOwner,
            Call::ObjCap(KeplerObjRef(0x12)),
            Call::Predicate,
            marker(1, 1, 1, KeplerTraceTag::FifoReleaseChannel),
            Call::ClassOwner,
            release(0),
            Call::ObjectControl(KeplerObjRef(0x12)),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            Call::MemUnmap(0x4000),
            Call::MemRelease(0x4000),
            Call::MemUnmap(0x3000),
            Call::MemRelease(0x3000),
            Call::ObjectIndex(KeplerObjRef(0x12)),
            release(1),
            marker(1, 1, 0, KeplerTraceTag::FifoReleaseChannel),
        ];
        assert_eq!(rec.calls, expected_full);
        let slot = channel.channel_mem[1].unwrap();
        assert_eq!(slot.backing, 0);
        assert_eq!(slot.mapping, 0);
    }
    #[test]
    fn sparse_class_mask_visits_every_set_bit() {
        let dev = device(5);
        let ctl = control();
        let mut channel = KeplerChannelState::new();
        let mut refs = KeplerHwStateRefs::new(0xabc);
        let mut rec = Recorder::new();
        rec.class_cap = 0x90;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0;
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13)), (7, KeplerObjRef(0x14))];
        rec.indices = vec![
            (KeplerObjRef(0x12), 1),
            (KeplerObjRef(0x13), 2),
            (KeplerObjRef(0x14), 3),
        ];
        assert_eq!(
            fifo_channel_hw_state_alloc_gk104(&mut rec, &dev, &ctl, &mut channel, Some(&mut refs),),
            NvStatus::OK
        );
        assert_eq!(refs.refs[0].refcount, 0);
        assert_eq!(refs.refs[1].refcount, 1);
        assert_eq!(refs.refs[2].refcount, 1);
        assert_eq!(refs.refs[3].refcount, 1);
        let bit4 = rec
            .calls
            .iter()
            .position(|call| matches!(call, Call::ObjectForBit(4)))
            .unwrap();
        let bit7 = rec
            .calls
            .iter()
            .position(|call| matches!(call, Call::ObjectForBit(7)))
            .unwrap();
        assert!(bit4 < bit7);
        assert!(rec.calls.contains(&Call::ObjectIndex(KeplerObjRef(0x13))));
        assert!(rec.calls.contains(&Call::ObjectIndex(KeplerObjRef(0x14))));
        assert_eq!(
            rec.calls[rec.calls.len() - 2..],
            [
                release(1),
                marker(1, 1, 0, KeplerTraceTag::FifoChannelAllocMem),
            ]
        );
    }
    #[test]
    fn set_channel_in_use_all_ineligible_returns_initial_ffff() {
        let dev = device(5);
        let mut rec = Recorder::new();
        rec.class_cap = 0x10;
        rec.owner = KeplerObjRef(0x12);
        rec.owner_bit_index = 0;
        rec.predicate = true;
        rec.objects = vec![(4, KeplerObjRef(0x13))];
        rec.dynamic = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        rec.flag_ab3 = vec![(KeplerObjRef(0x12), false), (KeplerObjRef(0x13), false)];
        let status = fifo_set_channel_in_use_gk104(&mut rec, &dev, 0x1234, 0, 1, 2);
        assert_eq!(status, NvStatus(0xffff));
        assert!(!rec
            .calls
            .iter()
            .any(|call| matches!(call, Call::InUseCore { .. })));
        assert!(rec.calls.contains(&Call::ObjectForBit(4)));
        assert!(rec.calls.contains(&Call::DynamicActive(KeplerObjRef(0x13))));
        assert_eq!(
            &rec.calls[rec.calls.len() - 3..],
            [
                release(1),
                marker(1, 0, 0, KeplerTraceTag::Space),
                Call::ObjectControl(device_ref()),
            ]
        );
    }
}
