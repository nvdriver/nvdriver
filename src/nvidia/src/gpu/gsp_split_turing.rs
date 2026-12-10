//! Turing (TU10x / TU11x) values of the kernel side of a GPU run by GSP-RM where they differ from the RTX 3090 the
//! split-RM path (`kernel/ga10x*.rs`) was written against. Mirrors NVIDIA's open 580.178.04 RM:
//!
//!  - the engines the kernel side exposes (`kceUpdateClassDB_KERNEL`, `kernel_ce.c:618-657`: the copy engines GSP-RM
//!    reports stubbed leave the class DB; `gpuUpdateEngineTable_IMPL`, `gpu.c:4891`: an engine without a class is
//!    not listed). A TU116 has five copy engines (COPY0..COPY4, `gpuGetEngClassDescriptorList_TU116`:
//!    `TURING_DMA_COPY_A` on CE0..CE4) and no SEC2 class (an AD10x has one: see `engine_exposed`).

/// `NV2080_ENGINE_TYPE_SEC2`.
const ENGINE_SEC2: u32 = 0x26;
/// `NV2080_ENGINE_TYPE_COPY0` and the copy engines of `NV2080_ENGINE_TYPE_COPY_SIZE`.
const ENGINE_COPY0: u32 = 9;
const ENGINE_COPIES: u32 = 10;

/// Whether the kernel side exposes engine `t` (`NV2080_ENGINE_TYPE`): in `GspStaticConfigInfo.engineCaps`, not SEC2
/// unless the chip's class table has a SEC2 class (`sec2_class`: none on a TU116 [S]; 0xb6b9 / 0x95a1 on an AD10x
/// [O], whose stock GET_ENGINES_V2 lists 0x26), and not a copy engine in
/// `NV2080_CTRL_CE_UPDATE_CLASS_DB_PARAMS.stubbedCeMask`.
pub const fn engine_exposed(
    caps: &[u32; 3],
    stubbed_ce_mask: u32,
    sec2_class: bool,
    t: u32,
) -> bool {
    if t >= 96 || (t == ENGINE_SEC2 && !sec2_class) {
        return false;
    }
    if t >= ENGINE_COPY0
        && t < ENGINE_COPY0 + ENGINE_COPIES
        && stubbed_ce_mask >> (t - ENGINE_COPY0) & 1 != 0
    {
        return false;
    }
    caps[(t / 32) as usize] >> (t % 32) & 1 != 0
}

/// `stubbedCeMask` with the copy engines of `engineCaps` that GSP-RM's device info table gave no runlist added
/// (`runlist_valid`: bit t for `RM_ENGINE_TYPE` t, COPY0..9 = 9..18 as `NV2080_ENGINE_TYPE`): a channel on such an
/// engine has no work-submit token (`kfifoGenerateWorkSubmitToken_TU102`, `kernel_fifo_tu102.c:108-113`: a channel
/// without a runlist is NV_ERR_INVALID_STATE), so the engine is not offered to clients.
pub const fn stubbed_without_runlist(
    stubbed_ce_mask: u32,
    caps: &[u32; 3],
    runlist_valid: u64,
) -> u32 {
    let mut mask = stubbed_ce_mask;
    let mut i = 0;
    while i < ENGINE_COPIES {
        let t = ENGINE_COPY0 + i;
        if caps[0] >> t & 1 != 0 && runlist_valid >> t & 1 == 0 {
            mask |= 1 << i;
        }
        i += 1;
    }
    mask
}

/// The engine types of the stock GET_ENGINES_V2 reply [O] (`captures/gfx580/ad106m-engines-stock-580.json`, record
/// 182), checked like the class-list capture: command, status, length and count.
#[cfg(test)]
pub(crate) fn stock_ad106m_engines() -> [u32; 10] {
    let json = include_str!("../../../../captures/gfx580/ad106m-engines-stock-580.json");
    let rec = json.split_once("\"182\": {").expect("no record 182").1;
    let rec = &rec[..rec.find('}').expect("record 182 unterminated")];
    assert!(
        rec.contains("\"cmd\": \"0x20800170\""),
        "not GET_ENGINES_V2"
    );
    assert!(rec.contains("\"rc\": 0,"), "record 182 failed");
    let hex = rec.split_once("\"pout\": \"").expect("no pout").1;
    let hex = &hex[..hex.find('"').expect("pout unterminated")];
    assert!(
        hex.len() >= 2 * 4 * 11,
        "pout shorter than count + 10 engines"
    );
    let word = |i: usize| {
        (0..4).fold(0u32, |a, k| {
            a | u32::from_str_radix(&hex[8 * i + 2 * k..8 * i + 2 * k + 2], 16).expect("hex")
                << (8 * k)
        })
    };
    assert_eq!(word(0), 10);
    core::array::from_fn(|i| word(1 + i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposed_engines_of_the_gtx_1660_super() {
        // engineCaps[0] of the card as GSP-RM 580.178.04 reported it: GR0, COPY0..4, NVDEC0, NVENC0
        let caps = [0x0808_3e02u32, 0, 0];
        for t in [1u32, 9, 10, 11, 12, 13, 0x13, 0x1b] {
            assert!(engine_exposed(&caps, 0, false, t), "{t:#x}");
        }
        for t in [0u32, 2, 14, 0x26, 0x33, 95, 96, 200] {
            assert!(!engine_exposed(&caps, 0, false, t), "{t:#x}");
        }
        // COPY0, COPY1 and COPY4 stubbed: only COPY2 and COPY3 stay
        let stubbed = 0b1_0011;
        assert!(!engine_exposed(&caps, stubbed, false, 9));
        assert!(!engine_exposed(&caps, stubbed, false, 10));
        assert!(engine_exposed(&caps, stubbed, false, 11));
        assert!(engine_exposed(&caps, stubbed, false, 12));
        assert!(!engine_exposed(&caps, stubbed, false, 13));
        assert!(engine_exposed(&caps, stubbed, false, 1));
        // SEC2 in the caps is not exposed without a SEC2 class (TU116 [S])
        assert!(!engine_exposed(&[0, 1 << 6, 0], 0, false, 0x26));
    }

    #[test]
    fn sec2_follows_the_class_table() {
        // AD106M [O]: with the SEC2 class, the exposed engines are exactly the stock reply, SEC2 (0x26) included
        let list = stock_ad106m_engines();
        let mut caps = [0u32; 3];
        for e in list {
            caps[(e / 32) as usize] |= 1 << (e % 32);
        }
        assert!(list.contains(&ENGINE_SEC2));
        for t in 0..100u32 {
            assert_eq!(
                engine_exposed(&caps, 0, true, t),
                list.contains(&t),
                "{t:#x}"
            );
        }
        // without the class (TU116 [S], unverified chips) SEC2 alone goes
        assert!(!engine_exposed(&caps, 0, false, 0x26));
        assert!(engine_exposed(&caps, 0, false, 0x33));
        // the class does not conjure an engine the caps lack
        assert!(!engine_exposed(&[0, 0, 0], 0, true, 0x26));
    }

    #[test]
    fn copy_engines_without_a_runlist_are_not_exposed() {
        let caps = [0x0808_3e02u32, 0, 0];
        // every copy engine of the caps has a runlist: nothing added
        assert_eq!(stubbed_without_runlist(0, &caps, 0x3e02), 0);
        assert_eq!(stubbed_without_runlist(0b1_0000, &caps, 0x3e02), 0b1_0000);
        // only GR0, COPY2 and COPY3 with a runlist: COPY0, COPY1 and COPY4 go
        let m = stubbed_without_runlist(0, &caps, 1 << 1 | 1 << 11 | 1 << 12);
        assert_eq!(m, 0b1_0011);
        assert!(!engine_exposed(&caps, m, false, 9));
        assert!(engine_exposed(&caps, m, false, 11));
        assert!(engine_exposed(&caps, m, false, 1));
        // an engine that is not in the caps is not marked
        assert_eq!(
            stubbed_without_runlist(0, &[0x0000_0e02, 0, 0], 1 << 1),
            0b111
        );
    }
}
