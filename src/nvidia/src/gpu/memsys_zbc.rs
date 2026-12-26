//! The GV100 MemorySystem ZBC service: the function at MemorySystem+fa8
//! (`_nv045299rm`) that Graphics StateLoad calls with Graphics+1593 set, and
//! the MemorySystem bodies beneath it. It loads the default zero-bandwidth
//! clear tables (three colours, two depths, three stencils) into the LTC
//! broadcast registers and the PGRAPH GPC broadcast registers and clears every
//! other table entry.
//!
//! Compared with the original instructions by
//! `tools/check_gpu_graphics_zbc_binary.py`, which also shows that the original
//! service reproduces lines 157715-158241 of the physical V100 transcript.
//! Stock makes the same accesses on a GeForce GTX 1070
//! (`memsys_zbc_gp104_vectors.txt`), so the GP10x graphics start uses it too.
//!
//! Scope: the path outside PM resume. The restore mode of the original
//! (OBJMC+1ba, GPU+90c, a vGPU guest record or MemorySystem+8cf8), the
//! read-back verification selected by MemorySystem+1339, the tables without
//! PGRAPH words selected by MemorySystem+8cd0, MIG, a table index other than 0
//! and a Graphics that is already loaded are refused before any access.
use super::gr_load_sequence::{self as load, Error, Io, TIMEOUT};
use super::gr_zbc;
use crate::{le, rmapi::status};
use nv_rs_abi::NvStatus;

/// What MemorySystem+ff0 (`_nv045159rm`) returns: entries per table, index 0 unused.
pub const ENTRIES: u32 = 16;
/// The broadcast unit of the register objects `_nv044445rm` builds at
/// MemorySystem+8d00 (the last of them, which `_nv045002rm(.., -1)` selects).
const LTC_BROADCAST: u32 = 0x17e000;
const GPC_BROADCAST: u32 = 0x418000;
const INVALID_STATE: NvStatus = NvStatus(0x40);
const INSUFFICIENT_RESOURCES: NvStatus = NvStatus(0x80);

/// The default tables: constants in `.rodata` of the original object, read by
/// `_nv045294rm` (+0x4c53e64, stride 0x24), `_nv045295rm` (+0x4c53e48) and
/// `_nv045297rm` (+0x4c54068). The first entry of each table is immediate
/// operands of those functions. The oracle's `C` row carries the words.
pub const DEFAULT_COLOURS: [Colour; 3] = [
    Colour {
        ltc: [0; 4],
        graphics: [0; 4],
        format: 1,
        references: 0,
    },
    Colour {
        ltc: [0xffff_ffff; 4],
        graphics: [0x3f80_0000; 4],
        format: 2,
        references: 0,
    },
    Colour {
        ltc: [0x3f80_0000; 4],
        graphics: [0x3f80_0000; 4],
        format: 4,
        references: 0,
    },
];
pub const DEFAULT_DEPTHS: [(u32, u32); 2] = [(0, 1), (0x3f80_0000, 1)];
pub const DEFAULT_STENCILS: [(u32, u32); 3] = [(0, 1), (1, 1), (0xff, 1)];

/// One 0x28-byte record of the table at MemorySystem+1408.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Colour {
    /// +0: the four words written to the LTC.
    pub ltc: [u32; 4],
    /// +10: the four words written to PGRAPH.
    pub graphics: [u32; 4],
    /// +20.
    pub format: u32,
    /// +24.
    pub references: u32,
}

/// One 12-byte record of the depth (MemorySystem+1528) or stencil (+15e8) table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scalar {
    pub value: u32,
    pub format: u32,
    pub references: u32,
}

/// The ZBC state of MemorySystem for table index 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tables {
    pub colours: [Colour; 16],
    /// MemorySystem+1410: indexes a client may take.
    pub colour_mask: u64,
    /// MemorySystem+1418: the highest index in use.
    pub colour_last: u32,
    /// MemorySystem+1520.
    pub global_mask: u64,
    pub depths: [Scalar; 16],
    pub stencils: [Scalar; 16],
    /// MemorySystem+16a8, +16ac, +16b0, +16b4, +16b8.
    pub default_colours: u32,
    pub default_depths: u32,
    pub depth_last: u32,
    pub default_stencils: u32,
    pub stencil_last: u32,
}

impl Tables {
    /// The state `_nv045302rm` leaves when InitLocked (`_nv045880rm`) calls it
    /// on a new object: empty tables, indexes 1..15 free.
    pub const fn allocated() -> Self {
        Self {
            colours: [Colour {
                ltc: [0; 4],
                graphics: [0; 4],
                format: 0,
                references: 0,
            }; 16],
            colour_mask: 0xfffe,
            colour_last: 0,
            global_mask: 0xfffe,
            depths: [Scalar {
                value: 0,
                format: 0,
                references: 0,
            }; 16],
            stencils: [Scalar {
                value: 0,
                format: 0,
                references: 0,
            }; 16],
            default_colours: 0,
            default_depths: 0,
            depth_last: 0,
            default_stencils: 0,
            stencil_last: 0,
        }
    }

    /// [`Tables::allocated`] written in place, for storage that cannot be
    /// passed by value.
    pub fn reset(&mut self) {
        for colour in self.colours.iter_mut() {
            *colour = core::hint::black_box(Colour {
                ltc: [0; 4],
                graphics: [0; 4],
                format: 0,
                references: 0,
            });
        }
        for scalar in self.depths.iter_mut().chain(self.stencils.iter_mut()) {
            *scalar = core::hint::black_box(Scalar {
                value: 0,
                format: 0,
                references: 0,
            });
        }
        self.colour_mask = 0xfffe;
        self.colour_last = 0;
        self.global_mask = 0xfffe;
        self.default_colours = 0;
        self.default_depths = 0;
        self.depth_last = 0;
        self.default_stencils = 0;
        self.stencil_last = 0;
    }
}

/// `_nv045160rm(gpu, memory system, 0, params)`: the 56-byte reply to
/// `NV9096_CTRL_CMD_GET_ZBC_CLEAR_TABLE_ENTRY` (`0x90960107`, `_nv061402rm`) from the tables [`run`]
/// leaves while no client has added an entry. Only the values of the requested table are written; an
/// entry nobody set gives zeros and is not valid.
pub fn default_table_entry(params: &mut [u8]) -> NvStatus {
    let (Some(index), Some(table)) = (le::get::u32(params, 0x2c), le::get::u32(params, 0x34))
    else {
        return status::INVALID_PARAM_STRUCT;
    };
    if !(1..ENTRIES).contains(&index) {
        return status::INVALID_ARGUMENT;
    }
    let position = index as usize - 1;
    let (format, valid) = match table {
        1 => {
            let entry = DEFAULT_COLOURS.get(position);
            for word in 0..4 {
                let [ltc, graphics] =
                    entry.map_or([0; 2], |entry| [entry.ltc[word], entry.graphics[word]]);
                le::set::u32(params, 4 * word, ltc);
                le::set::u32(params, 0x10 + 4 * word, graphics);
            }
            (entry.map_or(0, |entry| entry.format), entry.is_some())
        }
        2 | 3 => {
            let (entries, offset): (&[(u32, u32)], usize) = if table == 2 {
                (&DEFAULT_DEPTHS, 0x20)
            } else {
                (&DEFAULT_STENCILS, 0x24)
            };
            let entry = entries.get(position);
            let (value, format) = entry.copied().unwrap_or((0, 0));
            le::set::u32(params, offset, value);
            (format, entry.is_some())
        }
        _ => return status::INVALID_ARGUMENT,
    };
    le::set::u32(params, 0x28, format);
    params[0x30] = u8::from(valid);
    NvStatus::OK
}

/// Selectors of original branches this module refuses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refused {
    /// OBJMC+1ba or GPU+90c set, MemorySystem+8cf8 non-zero in its low 40
    /// bits, or a vGPU guest record with byte +6708 (`_nv045407rm`): the
    /// service replays the tables through `_nv045620rm` instead.
    pub restore: bool,
    /// MemorySystem+1339: no idle waits, LTC read-back per LTC.
    pub memsys_1339: bool,
    /// MemorySystem+8cd0: colour entries without PGRAPH words.
    pub memsys_8cd0: bool,
    /// Graphics+1591 (loaded): the FIFO engine is disabled around the updates.
    pub gr_1591: bool,
    /// `_nv041838rm` and `_nv041839rm` true: the default colour count is reset.
    pub mig_in_use: bool,
}

/// State the service reads besides the tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// MemorySystem+8cb1: registry `RMDisableZBCDefaultLoad` non-zero
    /// (PreInitUnlocked `_nv045897rm`).
    pub disable_default_load: bool,
    /// MemorySystem+8cb2, 1 from the GV100 initializer `_nv005807rm`.
    pub supported: bool,
    /// Dwords +164 and +168 of the GPU+2100 object (OBJRC): with 0x2b and a
    /// non-zero second word the colour step does not wait for idle.
    pub rc_164: u32,
    pub rc_168: u32,
    /// Graphics+160c.
    pub three_d: bool,
    /// Graphics+1593 as the caller left it; `_nv033298rm` sets it.
    pub gr_1593: bool,
    pub idle: load::Idle,
    pub lpwr: load::Lpwr,
    pub refused: Refused,
}

/// The reason [`run`] would refuse, without touching anything.
pub fn refusal(config: &Config, tables: &Tables, argument: u32) -> Option<&'static str> {
    let refused = &config.refused;
    let checks = [
        (argument != 0, "ZBC table index other than 0"),
        (refused.restore, "ZBC restore mode"),
        (refused.memsys_1339, "MemorySystem+1339"),
        (refused.memsys_8cd0, "MemorySystem+8cd0"),
        (refused.gr_1591, "ZBC update with Graphics loaded"),
        (refused.mig_in_use, "MIG in use"),
        (
            tables.colour_mask >> ENTRIES != 0,
            "colour mask beyond the table",
        ),
        (
            tables.colour_last >= ENTRIES
                || tables.depth_last >= ENTRIES
                || tables.stencil_last >= ENTRIES
                || tables.default_colours >= ENTRIES
                || tables.default_depths >= ENTRIES
                || tables.default_stencils >= ENTRIES,
            "ZBC counter beyond the table",
        ),
    ];
    checks
        .iter()
        .find(|(refuse, _)| *refuse)
        .map(|(_, text)| *text)
}

/// `_nv045032rm`: the lowest free index, or the table size with an empty mask.
fn lowest(mask: u64) -> u32 {
    if mask == 0 {
        ENTRIES
    } else {
        mask.trailing_zeros()
    }
}

/// `_nv045027rm`: the highest free index, or the table size with an empty mask.
fn highest(mask: u64) -> u32 {
    if mask == 0 {
        ENTRIES
    } else {
        63 - mask.leading_zeros()
    }
}

/// `_nv045406rm`.
fn free(mask: u64, index: u32) -> bool {
    u64::from(1u32 << (index & 31)) & mask != 0
}

type Step<T, I> = Result<T, Error<<I as Io>::Unavailable>>;

struct Service<'a, I: Io> {
    io: &'a mut I,
    config: &'a Config,
    tables: &'a mut Tables,
}

impl<I: Io> Service<'_, I> {
    fn read(&mut self, offset: u32) -> Step<u32, I> {
        self.io.read(offset).map_err(Error::Unavailable)
    }
    fn write(&mut self, offset: u32, value: u32) -> Step<(), I> {
        self.io.write(offset, value).map_err(Error::Unavailable)
    }
    fn timeout_start(&mut self) -> Step<(), I> {
        self.io.timeout_start().map_err(Error::Unavailable)
    }
    fn wait_idle(&mut self) -> Step<NvStatus, I> {
        load::wait_idle(self.io, &self.config.idle)
    }
    /// `_nv033722rm(gpu, graphics, argument)` at the end of each new entry.
    fn lpwr(&mut self) -> Step<NvStatus, I> {
        load::lpwr_033722(self.io, &self.config.lpwr, self.config.gr_1593)
    }

    fn ltc_select(&mut self, index: u32) -> Step<(), I> {
        let word = self.read(LTC_BROADCAST + 0x338)?;
        self.write(LTC_BROADCAST + 0x338, word & 0xffff_fff0 | index & 0xf)
    }
    /// MemorySystem+fc0 `_nv045846rm(.., index, values, 4)`; +b10
    /// (`_nv044754rm`) reads the LTC count first.
    fn ltc_colour(&mut self, index: u32, values: [u32; 4]) -> Step<(), I> {
        self.read(0x12006c)?;
        self.ltc_select(index)?;
        for (position, value) in values.into_iter().enumerate() {
            self.write(LTC_BROADCAST + 0x33c + 4 * position as u32, value)?;
        }
        Ok(())
    }
    /// MemorySystem+fc8 `_nv045850rm`.
    fn ltc_depth(&mut self, index: u32, value: u32) -> Step<(), I> {
        self.ltc_select(index)?;
        self.write(LTC_BROADCAST + 0x34c, value)
    }
    /// MemorySystem+1018 `_nv045854rm`.
    fn ltc_stencil(&mut self, index: u32, value: u32) -> Step<(), I> {
        self.ltc_select(index)?;
        self.write(LTC_BROADCAST + 0x204, value)
    }

    /// MemorySystem+fb0 `_nv045607rm`: every free colour index and all depth
    /// and stencil indexes are zeroed in the LTC. Graphics+1440
    /// (`_nv033614rm`) is empty.
    fn clear_ltc(&mut self) -> Step<(), I> {
        for index in 1..ENTRIES {
            if self.tables.default_colours < index && free(self.tables.colour_mask, index) {
                self.ltc_colour(index, [0; 4])?;
            }
        }
        for index in 1..ENTRIES {
            self.ltc_depth(index, 0)?;
            self.ltc_stencil(index, 0)?;
        }
        Ok(())
    }

    /// MemorySystem+1030 `_nv046051rm`: an entry equal to the request takes
    /// another reference.
    fn colour_duplicate(&mut self, request: &Colour) -> bool {
        let tables = &mut *self.tables;
        for index in 1..=tables.colour_last {
            if index > tables.default_colours && !free(tables.colour_mask, index) {
                continue;
            }
            let entry = &mut tables.colours[index as usize];
            if entry.references != 0
                && entry.graphics == request.graphics
                && entry.format == request.format
            {
                if entry.ltc == request.ltc {
                    entry.references += 1;
                    return true;
                }
                return false; // logged by the original
            }
        }
        false
    }

    /// MemorySystem+ff8 `_nv044215rm(.., 16, request)` through `_nv044211rm`:
    /// a new colour entry.
    fn set_colour(&mut self, request: &Colour) -> Step<NvStatus, I> {
        self.timeout_start()?; // _nv044211rm
        if self.colour_duplicate(request) {
            return Ok(NvStatus::OK);
        }
        let index = if self.tables.colour_last == self.tables.default_colours {
            let index = lowest(self.tables.colour_mask);
            if index >= ENTRIES {
                return Ok(INVALID_STATE);
            }
            index
        } else {
            self.tables.colour_last + 1
        };
        if !free(self.tables.colour_mask, index) && self.tables.default_colours < index {
            return Ok(INSUFFICIENT_RESOURCES);
        }
        if index >= ENTRIES {
            return Err(Error::Unsupported("colour index beyond the table"));
        }
        if self.tables.colours[index as usize].references != 0 {
            return Ok(INVALID_STATE);
        }
        self.timeout_start()?;
        let config = *self.config;
        let idle = config.idle;
        if !idle.gpu_917
            && !idle.gpu_918
            && !idle.gpu_919
            && !idle.gpu_926
            && !(config.rc_164 == 0x2b && config.rc_168 != 0)
            && self.wait_idle()? == TIMEOUT
        {
            return Ok(TIMEOUT);
        }
        self.ltc_colour(index, request.ltc)?;
        let entry = &mut self.tables.colours[index as usize];
        entry.ltc = request.ltc;
        entry.graphics = request.graphics;
        entry.format = request.format;
        for (position, value) in request.graphics.into_iter().enumerate() {
            self.write(
                GPC_BROADCAST + 4 * index + 0xc + 0x3c * position as u32,
                value,
            )?;
        }
        gr_zbc::colour_format(self.io, config.three_d, index, false, request.format)?;
        self.tables.colours[index as usize].references += 1;
        self.tables.colour_last = index;
        self.lpwr()
    }

    /// `_nv045294rm(.., 0, 0)`.
    fn colour_defaults(&mut self) -> Step<NvStatus, I> {
        if lowest(self.tables.colour_mask) >= ENTRIES {
            return Ok(INVALID_STATE);
        }
        let first = lowest(self.tables.colour_mask);
        for index in first..=self.tables.colour_last {
            self.tables.colours[index as usize].references = 0;
        }
        let count = self.tables.default_colours;
        self.tables.colour_last = count;
        if self.config.disable_default_load {
            return Ok(NvStatus::OK);
        }
        if count != 0 {
            // The defaults of an earlier run stay as they are.
            self.tables.colour_mask &= !(u64::MAX >> (!count & 0x3f));
            return Ok(NvStatus::OK);
        }
        self.tables.default_colours = DEFAULT_COLOURS.len() as u32;
        for (position, request) in DEFAULT_COLOURS.iter().enumerate() {
            self.tables.colours[position + 1].references = 0;
            let status = self.set_colour(request)?;
            if status != NvStatus::OK {
                return Ok(status);
            }
        }
        let count = self.tables.default_colours;
        let keep = !(u64::MAX >> ((count ^ 0x3f) & 0x3f));
        self.tables.global_mask &= keep;
        self.tables.colour_mask &= keep;
        self.tables.colour_last = count;
        Ok(NvStatus::OK)
    }

    /// MemorySystem+fe8 `_nv044218rm(.., 0x10, request)`: a new depth entry.
    fn set_depth(&mut self, value: u32, format: u32) -> Step<NvStatus, I> {
        self.timeout_start()?; // _nv044211rm
        let tables = &mut *self.tables;
        // _nv046052rm.
        for index in 1..=tables.depth_last {
            let entry = &mut tables.depths[index as usize];
            if entry.references != 0 && entry.value == value && entry.format == format {
                entry.references += 1;
                return Ok(NvStatus::OK);
            }
        }
        let index = tables.depth_last + 1;
        if index >= ENTRIES {
            return Ok(INSUFFICIENT_RESOURCES);
        }
        self.timeout_start()?;
        if self.wait_idle()? == TIMEOUT {
            return Ok(TIMEOUT);
        }
        self.ltc_depth(index, value)?;
        let entry = &mut self.tables.depths[index as usize];
        entry.value = value;
        entry.format = format;
        self.write(GPC_BROADCAST + 4 * index + 0x10c, value)?;
        gr_zbc::depth_format(self.io, self.config.three_d, index, false, format)?;
        self.tables.depths[index as usize].references += 1;
        self.tables.depth_last += 1;
        self.lpwr()
    }

    /// `_nv045295rm(.., 0, 0)`.
    fn depth_defaults(&mut self) -> Step<NvStatus, I> {
        for index in 0..=self.tables.depth_last {
            self.tables.depths[index as usize].references = 0;
        }
        self.tables.default_depths = 0;
        self.tables.depth_last = 0;
        if self.config.disable_default_load {
            return Ok(NvStatus::OK);
        }
        self.tables.default_depths = DEFAULT_DEPTHS.len() as u32;
        for (value, format) in DEFAULT_DEPTHS {
            let status = self.set_depth(value, format)?;
            if status != NvStatus::OK {
                return Ok(status);
            }
        }
        self.tables.depth_last = self.tables.default_depths;
        Ok(NvStatus::OK)
    }

    /// MemorySystem+1000 `_nv044221rm(.., 0x10, request)`: a new stencil entry.
    fn set_stencil(&mut self, value: u32, format: u32) -> Step<NvStatus, I> {
        self.timeout_start()?; // _nv044211rm
        let tables = &mut *self.tables;
        // MemorySystem+1038 _nv046054rm.
        for index in 1..=tables.stencil_last {
            let entry = &mut tables.stencils[index as usize];
            if entry.references != 0 && entry.value == value && entry.format == format {
                entry.references += 1;
                return Ok(NvStatus::OK);
            }
        }
        let index = tables.stencil_last + 1;
        if index >= ENTRIES {
            return Ok(INSUFFICIENT_RESOURCES);
        }
        self.ltc_stencil(index, value)?;
        let entry = &mut self.tables.stencils[index as usize];
        entry.value = value;
        entry.format = format;
        // The original passes the low byte of the value.
        self.write(GPC_BROADCAST + 4 * index + 0x158, value & 0xff)?;
        gr_zbc::stencil_format(self.io, self.config.three_d, index, false, format)?;
        self.tables.stencils[index as usize].references += 1;
        self.tables.stencil_last += 1;
        self.lpwr()
    }

    /// MemorySystem+1008 `_nv045297rm(.., 0, 0)`.
    fn stencil_defaults(&mut self) -> Step<NvStatus, I> {
        for index in 0..=self.tables.stencil_last {
            self.tables.stencils[index as usize].references = 0;
        }
        self.tables.default_stencils = 0;
        self.tables.stencil_last = 0;
        if self.config.disable_default_load {
            return Ok(NvStatus::OK);
        }
        self.tables.default_stencils = DEFAULT_STENCILS.len() as u32;
        for (value, format) in DEFAULT_STENCILS {
            let status = self.set_stencil(value, format)?;
            if status != NvStatus::OK {
                return Ok(status);
            }
        }
        self.tables.stencil_last = self.tables.default_stencils;
        Ok(NvStatus::OK)
    }

    /// MemorySystem+fd8 `_nv044702rm(.., 0, 1)`: every free colour index.
    fn clear_colours(&mut self) -> Step<NvStatus, I> {
        if lowest(self.tables.colour_mask) >= ENTRIES || highest(self.tables.colour_mask) >= ENTRIES
        {
            return Ok(INVALID_STATE);
        }
        let mut index = lowest(self.tables.colour_mask);
        while index <= highest(self.tables.colour_mask) {
            let entry = &mut self.tables.colours[index as usize];
            entry.references = 0;
            entry.format = 0;
            self.ltc_colour(index, [0; 4])?;
            let entry = &mut self.tables.colours[index as usize];
            entry.ltc = [0; 4];
            entry.graphics = [0; 4];
            gr_zbc::colour_format(self.io, self.config.three_d, index, true, 0)?;
            index += 1;
        }
        self.tables.colour_last = self.tables.default_colours;
        Ok(NvStatus::OK)
    }

    /// MemorySystem+fd0 `_nv044709rm(.., 0, 1)`: client entries are dropped.
    fn clear_clients(&mut self) -> Step<NvStatus, I> {
        if !self.config.supported {
            return Ok(NvStatus::OK);
        }
        self.timeout_start()?;
        if self.wait_idle()? == TIMEOUT {
            return Ok(TIMEOUT);
        }
        let status = self.clear_colours()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        // MemorySystem+fe0 _nv044704rm(.., 1).
        for index in self.tables.default_depths + 1..ENTRIES {
            self.tables.depths[index as usize] = Scalar::default();
            self.ltc_depth(index, 0)?;
            gr_zbc::depth_format(self.io, self.config.three_d, index, true, 0)?;
        }
        self.tables.depth_last = self.tables.default_depths;
        // MemorySystem+1028 _nv044706rm(.., 1).
        for index in self.tables.default_stencils + 1..ENTRIES {
            self.tables.stencils[index as usize] = Scalar::default();
            self.ltc_stencil(index, 0)?;
            gr_zbc::stencil_format(self.io, self.config.three_d, index, true, 0)?;
        }
        self.tables.stencil_last = self.tables.default_stencils;
        Ok(NvStatus::OK)
    }

    /// `_nv045612rm`, `_nv045613rm` and MemorySystem+1010 `_nv045615rm`:
    /// entries clients still hold are written again. After `clear_clients`
    /// none is left; one that is (the service not supported) is refused.
    fn replay_clients(&mut self) -> Step<NvStatus, I> {
        let tables = &*self.tables;
        let first = lowest(tables.colour_mask);
        if first >= ENTRIES {
            return Ok(INVALID_STATE);
        }
        let colours = (first..=tables.colour_last)
            .any(|index| tables.colours[index as usize].references != 0);
        let depths = (tables.default_depths + 1..=tables.depth_last)
            .any(|index| tables.depths[index as usize].references != 0);
        let stencils = (tables.default_stencils + 1..=tables.stencil_last)
            .any(|index| tables.stencils[index as usize].references != 0);
        if colours || depths || stencils {
            return Err(Error::Unsupported("replay of client ZBC entries"));
        }
        Ok(NvStatus::OK)
    }

    fn run(&mut self) -> Step<NvStatus, I> {
        self.clear_ltc()?;
        let status = self.colour_defaults()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        let status = self.depth_defaults()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        let status = self.stencil_defaults()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        let status = self.clear_clients()?;
        if status != NvStatus::OK {
            return Ok(status);
        }
        self.replay_clients()
    }
}

/// `_nv045299rm(gpu, memory system, argument)` for a GV100 outside PM resume.
///
/// Returns what the original returns; Graphics StateLoad ignores it. A
/// non-zero status leaves the tables and the registers as far as the original
/// got. `Error::Unsupported` from [`refusal`] comes before any access.
pub fn run<I: Io>(
    io: &mut I,
    config: &Config,
    tables: &mut Tables,
    argument: u32,
) -> Result<NvStatus, Error<I::Unavailable>> {
    if let Some(text) = refusal(config, tables, argument) {
        return Err(Error::Unsupported(text));
    }
    Service { io, config, tables }.run()
}

#[cfg(test)]
#[path = "memsys_zbc_tests.rs"]
pub(crate) mod tests;
