//! The script interpreter on made-up scripts (no VBIOS bytes in the repository). [`rom`] is a
//! small assembler shared with the bring-up tests.
extern crate std;
use super::*;
use crate::gpu::test_mmio::MockBar0;
use std::vec::Vec;

pub(crate) mod rom {
    use super::*;

    pub(crate) const BIT_AT: usize = 0x10;
    const TOKENS: [(u8, u16); 2] = [(b'I', 0x60), (b'U', 0x80)];
    const CONDITIONS_AT: usize = 0x100;
    pub(crate) const DISPLAY_AT: usize = 0x400;

    pub(crate) const HEAD: u32 = RELOC_HEAD;
    pub(crate) const SOR: u32 = RELOC_SOR;
    pub(crate) const LINK: u32 = RELOC_LINK;

    /// A ROM image that scripts and tables are appended to.
    pub(crate) struct Rom {
        pub(crate) bytes: Vec<u8>,
        next: usize,
    }

    impl Rom {
        /// BIT directory with tokens `'I'` and `'U'`, an empty condition table and an
        /// empty display script table; code goes to `0x1000` and up.
        pub(crate) fn new() -> Self {
            let mut r = Self {
                bytes: std::vec![0u8; 0x4000],
                next: 0x1000,
            };
            let hdr = [
                0xff,
                0xb8,
                b'B',
                b'I',
                b'T',
                0,
                0,
                0,
                12,
                6,
                TOKENS.len() as u8,
                0,
            ];
            r.put(BIT_AT, &hdr);
            for (i, (id, ptr)) in TOKENS.into_iter().enumerate() {
                let at = BIT_AT + 12 + 6 * i;
                r.put(at, &[id, 1, 2, 0]);
                r.put(at + 4, &ptr.to_le_bytes());
            }
            r.put16(0x60 + CONDITION_TABLE_PTR, CONDITIONS_AT);
            r.put16(0x80, DISPLAY_AT);
            r.put(DISPLAY_AT, &[DISPLAY_TABLE_VERSION, 5, 2, 0, 0]);
            r
        }

        pub(crate) fn put(&mut self, at: usize, data: &[u8]) {
            self.bytes[at..at + data.len()].copy_from_slice(data);
        }

        pub(crate) fn put16(&mut self, at: usize, v: usize) {
            self.put(at, &(v as u16).to_le_bytes());
        }

        pub(crate) fn condition(&mut self, index: u8, reg: u32, mask: u32, value: u32) {
            let at = CONDITIONS_AT + usize::from(index) * CONDITION_ENTRY_LEN;
            self.put(at, &words(&[reg, mask, value]));
        }

        /// Appends the ops and returns their offset.
        pub(crate) fn script(&mut self, ops: &[Vec<u8>]) -> usize {
            let at = self.next;
            for op in ops {
                self.put(self.next, op);
                self.next += op.len();
            }
            at
        }

        pub(crate) fn tables(&self) -> ScriptTables {
            ScriptTables::find(&self.bytes, BIT_AT as u32).unwrap()
        }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn op(code: u8, w: &[u32]) -> Vec<u8> {
        let mut v = std::vec![code];
        v.extend(words(w));
        v
    }

    pub(crate) fn wr(reg: u32, v: u32) -> Vec<u8> {
        op(0x7a, &[reg, v])
    }
    pub(crate) fn rmw(reg: u32, and: u32, or: u32) -> Vec<u8> {
        op(0x6e, &[reg, and, or])
    }
    pub(crate) fn and_not(reg: u32, bits: u32) -> Vec<u8> {
        op(0x47, &[reg, bits])
    }
    pub(crate) fn or(reg: u32, bits: u32) -> Vec<u8> {
        op(0x48, &[reg, bits])
    }
    pub(crate) fn seq(reg: u32, w: &[u32]) -> Vec<u8> {
        let mut v = op(0x58, &[reg]);
        v.push(w.len() as u8);
        v.extend(words(w));
        v
    }
    pub(crate) fn copy(src: u32, shift: i8, mask: u32, xor: u32, dst: u32, keep: u32) -> Vec<u8> {
        let mut v = op(0x5f, &[src]);
        v.push(shift as u8);
        v.extend(words(&[mask, xor, dst, keep]));
        v
    }
    pub(crate) fn call(at: usize) -> Vec<u8> {
        std::vec![0x5b, at as u8, (at >> 8) as u8]
    }
    pub(crate) fn delay(us: u16) -> Vec<u8> {
        std::vec![0x74, us as u8, (us >> 8) as u8]
    }
    pub(crate) fn dpcd(addr: u32, and: u8, or: u8) -> Vec<u8> {
        let mut v = op(0x98, &[addr]);
        v.extend([1, and, or]);
        v
    }
    pub(crate) fn raw(b: &[u8]) -> Vec<u8> {
        b.to_vec()
    }
    pub(crate) fn done() -> Vec<u8> {
        raw(&[0x71])
    }
}
use rom::*;

const T: Target = Target {
    head: 3,
    sor: 1,
    link_b: true,
    internal: false,
};

/// Registers from [`MockBar0`] and a flat DPCD.
struct Io {
    bar: MockBar0,
    dpcd: [u8; 0x200],
    dpcd_fails: bool,
}

impl Io {
    fn new() -> Self {
        Self {
            bar: MockBar0::new(),
            dpcd: [0; 0x200],
            dpcd_fails: false,
        }
    }
}

impl RegisterIo for Io {
    fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
        self.bar.rd32(offset)
    }
    fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
        self.bar.wr32(offset, value)
    }
}

impl DpcdAux for Io {
    fn dpcd_read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), NvStatus> {
        if self.dpcd_fails {
            return Err(NvStatus(0xffff));
        }
        buf.copy_from_slice(&self.dpcd[addr as usize..][..buf.len()]);
        Ok(())
    }
    fn dpcd_write(&mut self, addr: u32, data: &[u8]) -> Result<(), NvStatus> {
        self.dpcd[addr as usize..][..data.len()].copy_from_slice(data);
        Ok(())
    }
}

impl ScriptIo for Io {
    fn script_delay_us(&mut self, us: u32) {
        self.bar.delay_us(us)
    }
}

/// Checks and runs `ops` for `t`.
fn go(io: &mut Io, r: &mut Rom, ops: &[Vec<u8>], t: &Target) -> Result<(), ScriptError> {
    let at = r.script(ops);
    let tables = r.tables();
    check(&r.bytes, &tables, at, t, true)?;
    run(io, &r.bytes, &tables, at, t)
}

fn checked(r: &mut Rom, ops: &[Vec<u8>]) -> Result<(), ScriptError> {
    let at = r.script(ops);
    check(&r.bytes, &r.tables(), at, &T, true)
}

#[test]
fn operands_are_relocated_by_head_sor_and_link() {
    let t = Target {
        head: 2,
        sor: 3,
        link_b: true,
        internal: false,
    };
    assert_eq!(t.relocate(0x0061_c10c), 0x61_c10c);
    assert_eq!(t.relocate(0x8061_6600), 0x61_7600);
    assert_eq!(t.relocate(0x4061_c034), 0x61_d834);
    assert_eq!(t.relocate(0x6061_c10c), 0x61_d98c);
    let a = Target { link_b: false, ..t };
    assert_eq!(a.relocate(0x6061_c10c), 0x61_d90c);
}

#[test]
fn register_ops_follow_stock() {
    let mut io = Io::new();
    let mut r = Rom::new();
    io.bar
        .set(0x61_c930, 0xffff_00ff)
        .set(0x61_2488, 0x800)
        .set(0x61_c9c0, 0xf8);
    let ops = [
        wr(SOR | 0x61_c00c, 0x0505_0310),
        rmw(SOR | 0x61_c130, 0xffbf_ff00, 0x0040_00ff),
        and_not(0x61_2488, 0x800),
        or(0x61_2488, 0x431),
        // Right by 3 and left by 2 into two fields of one register.
        copy(SOR | 0x61_c1c0, 3, 0x1f, 0, SOR | 0x61_c0ec, !0x1f),
        copy(SOR | 0x61_c1c0, -2, 0x3e0, 0x20, SOR | 0x61_c0ec, !0x3e0),
        seq(SOR | 0x61_c040, &[1, 2, 3]),
        delay(50),
        raw(&[0x52, 0x8a, 0xfd, 0x02]),
        done(),
    ];
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(io.bar.get(0x61_c80c), 0x0505_0310);
    assert_eq!(io.bar.get(0x61_c930), 0xffff_00ff);
    assert_eq!(io.bar.get(0x61_2488), 0x431);
    assert_eq!(io.bar.get(0x61_c8ec), 0x1f | (0x3e0 ^ 0x20));
    assert_eq!([0, 4, 8].map(|i| io.bar.get(0x61_c840 + i)), [1, 2, 3]);
    assert_eq!(io.bar.delays_us, [50]);
}

#[test]
fn a_false_condition_skips_until_resume_and_not_inverts() {
    let mut io = Io::new();
    let mut r = Rom::new();
    r.condition(4, 0x61_2408, 0x80, 0x80);
    let sub = r.script(&[wr(0x61_c008, 1), done()]);
    let ops = [
        raw(&[0x75, 4]),
        wr(0x61_c000, 1),
        delay(9),
        call(sub),
        dpcd(0x102, 0, 0xff),
        raw(&[0x38]),
        wr(0x61_c010, 2),
        raw(&[0x38]),
        raw(&[0x72]),
        wr(0x61_c014, 3),
        done(),
    ];
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(io.bar.writes, [(0x61_c010, 2), (0x61_c014, 3)]);
    assert!(io.bar.delays_us.is_empty());
    assert_eq!(io.dpcd[0x102], 0);

    // The same script with the condition true runs everything up to the first inversion.
    let mut io = Io::new();
    io.bar.set(0x61_2408, 0x80);
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(
        io.bar.writes,
        [(0x61_c000, 1), (0x61_c008, 1), (0x61_c014, 3)]
    );
    assert_eq!(io.dpcd[0x102], 0xff);
}

#[test]
fn dp_conditions_clear_exec_or_jump_over_their_block() {
    let mut r = Rom::new();
    let block = wr(0x61_c000, 1);
    let ops = |cond: u8| {
        [
            raw(&[0x3a, cond, block.len() as u8]),
            block.clone(),
            wr(0x61_c004, 2),
            raw(&[0x72]),
            wr(0x61_c008, 3),
            done(),
        ]
    };
    // 0: internal panels only, up to the resume op.
    let mut io = Io::new();
    go(&mut io, &mut r, &ops(0), &T).unwrap();
    assert_eq!(io.bar.writes, [(0x61_c008, 3)]);
    let mut io = Io::new();
    go(
        &mut io,
        &mut r,
        &ops(0),
        &Target {
            internal: true,
            ..T
        },
    )
    .unwrap();
    assert_eq!(io.bar.writes.len(), 3);
    // 5: unknown to stock 580, the block alone is skipped.
    let mut io = Io::new();
    go(&mut io, &mut r, &ops(5), &T).unwrap();
    assert_eq!(io.bar.writes, [(0x61_c004, 2), (0x61_c008, 3)]);
    // 7 does something this interpreter does not know.
    assert_eq!(checked(&mut r, &ops(7)), Err(ScriptError::DpCondition(7)));
}

#[test]
fn a_timed_condition_waits_and_then_fails_the_script() {
    let mut r = Rom::new();
    r.condition(0x13, SOR | 0x61_c034, 0x8000_0000, 0);
    let ops = [raw(&[0x56, 0x13, 0xff]), wr(0x61_c000, 1), done()];
    let mut io = Io::new();
    io.bar.push_reads(0x61_c834, &[0x8000_0000, 0x8000_0000, 0]);
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(io.bar.delays_us, [1000, 1000]);
    assert_eq!(io.bar.writes, [(0x61_c000, 1)]);

    let mut io = Io::new();
    io.bar.set(0x61_c834, 0x8000_0000);
    assert_eq!(
        go(&mut io, &mut r, &ops, &T),
        Err(ScriptError::Timeout(0x13))
    );
    assert_eq!(io.bar.delays_us.iter().sum::<u32>(), TIMED_CONDITION_MAX_US);
    assert!(io.bar.writes.is_empty());
    // A short retry count is kept.
    let ops = [raw(&[0x56, 0x13, 1]), done()];
    io.bar.clear_logs();
    assert_eq!(
        go(&mut io, &mut r, &ops, &T),
        Err(ScriptError::Timeout(0x13))
    );
    assert_eq!(io.bar.delays_us.iter().sum::<u32>(), 100_000);
}

#[test]
fn a_dead_sink_does_not_stop_a_script_but_a_dead_register_does() {
    let mut r = Rom::new();
    let ops = [dpcd(0x107, 0xef, 0x10), wr(0x61_c000, 1), done()];
    let mut io = Io::new();
    io.dpcd[0x107] = 0x81;
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(io.dpcd[0x107], 0x91);
    io.dpcd_fails = true;
    go(&mut io, &mut r, &ops, &T).unwrap();
    assert_eq!(io.dpcd[0x107], 0x91);
    let lost = NvStatus(0xf);
    io.bar.fail_writes(0x61_c000, lost);
    assert_eq!(go(&mut io, &mut r, &ops, &T), Err(ScriptError::Hw(lost)));
}

#[test]
fn check_refuses_what_run_does_not_know() {
    let mut r = Rom::new();
    let bad_reg = |reg: u32| [wr(0x61_c000, 1), wr(reg, 1), done()];
    assert_eq!(
        checked(&mut r, &[raw(&[0x33, 2]), done()]),
        Err(ScriptError::Opcode(0x33))
    );
    for reg in [0x10_0ce0, 0x62_0000, 0x61_c001, 0xcffc, 0xf000] {
        assert_eq!(
            checked(&mut r, &bad_reg(reg)),
            Err(ScriptError::Address(reg))
        );
    }
    assert_eq!(checked(&mut r, &bad_reg(0xea80)), Ok(()));
    // Relocation moves a register out of the block: checked after relocation.
    assert_eq!(
        checked(&mut r, &bad_reg(HEAD | 0x61_f000)),
        Err(ScriptError::Address(0x62_0800))
    );
    assert_eq!(
        checked(&mut r, &[seq(0x61_fffc, &[1, 2]), done()]),
        Err(ScriptError::Address(0x62_0000))
    );
    // The block of an unknown DP condition is never decoded, its neighbours are.
    assert_eq!(
        checked(&mut r, &[raw(&[0x3a, 5, 2, 0x33, 2]), done()]),
        Ok(())
    );
    // The end of the image inside an op, a null script, endless recursion.
    let end = r.bytes.len();
    r.put(end - 2, &[0x7a, 0]);
    let t = r.tables();
    assert_eq!(
        check(&r.bytes, &t, end - 2, &T, true),
        Err(ScriptError::Bounds)
    );
    let at = 0x3000;
    r.put(at, &call(at));
    assert_eq!(check(&r.bytes, &t, at, &T, true), Err(ScriptError::TooLong));
    // A call to nothing is skipped, as in stock.
    assert_eq!(checked(&mut r, &[call(0), done()]), Ok(()));
    // DPCD ops where the caller has no sink.
    let at = r.script(&[dpcd(0x102, 0, 0), done()]);
    assert_eq!(
        check(&r.bytes, &t, at, &T, false),
        Err(ScriptError::Hw(NOT_SUPPORTED))
    );
}

#[test]
fn the_clock_script_is_found_by_output_protocol_and_pixel_clock() {
    let mut r = Rom::new();
    let script = r.script(&[done()]);
    let slow = r.script(&[done()]);
    let clocks = 0x700;
    r.put16(clocks, 10_000);
    r.put16(clocks + 2, script);
    r.put16(clocks + 4, 0);
    r.put16(clocks + 6, slow);
    let empty = 0x710;
    // Two DP outputs on one connector (links A and B) and an unused entry.
    r.put(DISPLAY_AT, &[DISPLAY_TABLE_VERSION, 5, 2, 3, 0]);
    for (i, (rec, mask)) in [(0x500usize, 0x0f42usize), (0, 0), (0x540, 0x0f82)]
        .into_iter()
        .enumerate()
    {
        r.put16(DISPLAY_AT + 5 + 2 * i, rec);
        if rec == 0 {
            continue;
        }
        r.put16(rec, 0x0006);
        r.put16(rec + 2, mask);
        r.put(rec + 4, &[1, 2]);
        for (p, (proto, table)) in [(8u8, empty), (9, clocks)].into_iter().enumerate() {
            let e = rec + DISPLAY_RECORD_PROTOCOLS + p * DISPLAY_PROTOCOL_LEN;
            r.put(e, &[proto, 0]);
            r.put16(e + 2, table);
        }
    }
    let t = r.tables();
    let find = |mask: u16, proto: u8, khz: u32| t.clock_script(&r.bytes, 6, mask, proto, khz);
    assert_eq!(find(0x0f82, 9, 135_000), Ok(Some(script)));
    assert_eq!(find(0x0f82, 9, 65_000), Ok(Some(slow)));
    // A clock table entry without a script, an unknown protocol, another output.
    assert_eq!(find(0x0f42, 8, 135_000), Ok(None));
    assert_eq!(find(0x0f82, 2, 135_000), Err(ScriptError::Bounds));
    assert_eq!(find(0x0f84, 9, 135_000), Err(ScriptError::Bounds));
}

#[test]
fn a_rom_without_the_tables_is_an_error() {
    let mut r = Rom::new();
    r.put16(0x80, 0);
    assert_eq!(
        ScriptTables::find(&r.bytes, BIT_AT as u32),
        Err(ScriptError::Bounds)
    );
    assert_eq!(
        ScriptTables::find(&[0u8; 0x40], BIT_AT as u32),
        Err(ScriptError::Bounds)
    );
}
