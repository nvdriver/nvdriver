//! HDMI sink publication across DRM probes and nonblocking atomic commits.
//! One zero-initialized instance per KMS device. The caller serializes all
//! access under conn_probe_lock, including completion of each RM control.

use super::modes::{hdmi_sink, HdmiLink, HdmiOutput, HdmiSink};
use super::{EBUSY, EINVAL};

impl HdmiLink {
    const DEFAULT_TMDS_MHZ: u16 = 340;

    /// 580.178.04 _nv003003kms: a 10 bpc RGB mode has 4/5 of the TMDS
    /// pixel clock budget. A deep framebuffer does not require deep output.
    /// RGB policy and the non-GSP rate bands are stock divergence SD-2119.
    pub fn output(
        self,
        core_class: u32,
        pixel_khz: u32,
        prefer_10: bool,
        // Active and total horizontal pixels for the GSP sink path.
        // The non-GSP trainer retains its clock-only selection.
        line: Option<(u32, u32)>,
    ) -> HdmiOutput {
        if pixel_khz == 0 || pixel_khz > super::modes::MAX_PIXEL_CLOCK_KHZ {
            return HdmiOutput::default();
        }
        // R580 nvkms-hal.c sets hdmiTmds10BpcMaxPClkMHz on these
        // cores. _nv003003kms checks the pixel clock independently of
        // the sink's character rate. FRL can still carry 10 bpc.
        let tmds_10bpc_ok = match core_class {
            0xc67d | 0xc77d | 0xc97d | 0xca7d | 0xcb7d | 0xcc7d => pixel_khz <= 324_000,
            _ => true,
        };
        let source_10bpc = u32::from(prefer_10);
        for bpc in [10, 8] {
            if bpc == 10 && (!prefer_10 || self.flags & Self::DC30 == 0) {
                continue;
            }
            let hz = u64::from(pixel_khz) * 125 * u64::from(bpc);
            // 580 _nv002675kms selects FRL when _nv003003kms rejects
            // TMDS and _nv002998kms confirms an assessed FRL link. The
            // sink's TMDS limit can be below the 600 MHz source limit.
            let max_mhz = match self.max_tmds_mhz {
                0 => Self::DEFAULT_TMDS_MHZ,
                mhz => mhz.min(600),
            };
            if (bpc != 10 || tmds_10bpc_ok) && hz <= u64::from(max_mhz) * 1_000_000 {
                return HdmiOutput {
                    bpc,
                    frl_rate: 0,
                    source_10bpc,
                };
            }
            // Without line geometry, bound the old four-lane estimate by
            // the 16b/18b payload. The GSP path accounts for active pixels
            // and reclaimable horizontal blanking separately.
            const FRL6_RGB_HZ: u64 = 4 * 12_000_000_000 * 16 / (18 * 24);
            let frl_rate = match line {
                Some((active, total)) => crate::rmapi::hdmi_frl::rgb_rate(
                    pixel_khz,
                    active,
                    total,
                    bpc,
                    self.max_frl_rate,
                ),
                None => match hz {
                    ..=880_000_000 => 3,
                    880_000_001..=1_180_000_000 => 4,
                    1_180_000_001..=1_480_000_000 => 5,
                    1_480_000_001..=FRL6_RGB_HZ => 6,
                    _ => 0,
                },
            };
            if frl_rate != 0 && frl_rate <= u32::from(self.max_frl_rate) {
                return HdmiOutput {
                    bpc,
                    frl_rate,
                    source_10bpc,
                };
            }
        }
        HdmiOutput::default()
    }
}

/// Shared with struct nv_rs_hdmi_sinks. The adapter samples the generation
/// before reading EDID and reports the result of each ready RM control.
#[repr(C)]
#[derive(Default)]
pub struct HdmiSinks {
    generation: [u64; 32],
    // Only hotplug invalidates the route, not a routine EDID read.
    route: [u64; 32],
    connected: u32,
    confirmed: u32,
    retry: u32,
    deferred: u32,
    ready: u32,
    pins: [u32; 32],
    sinks: [HdmiSink; 32],
    // Only a topology change invalidates a hold. A new EDID on the
    // same connection waits for submitted flips to drain.
    revoked: u32,
}

impl HdmiSinks {
    // The latest sample supersedes any queued one. A pinned slot is
    // published only on the last release, never between check and swap.
    fn stage(&mut self, id: u32, sink: HdmiSink) {
        let i = id.trailing_zeros() as usize;
        let Some(slot) = self.sinks.get_mut(i) else {
            return;
        };
        self.retry &= !id;
        self.confirmed &= !id;
        *slot = sink;
        if self.pins[i] == 0 {
            self.ready |= id;
        } else {
            self.deferred |= id;
        }
    }

    /// Hotplug may replace a sink without an intervening disconnected
    /// sample. Expire outstanding reads and retire even a held record.
    pub fn hotplug(&mut self, mut changed: u32) {
        while changed != 0 {
            let id = changed.isolate_lowest_one();
            let i = changed.trailing_zeros() as usize;
            self.generation[i] = self.generation[i].wrapping_add(1);
            self.route[i] = self.route[i].wrapping_add(1);
            if self.pins[i] != 0 {
                self.revoked |= id;
            }
            if self.connected & id != 0 {
                self.stage(id, HdmiSink::default());
            }
            changed &= changed - 1;
        }
    }

    /// Retire vanished IDs even when GET_SUPPORTED omits the connector.
    /// A short output array truncates classification, not presence.
    pub fn probe(&mut self, present: u32, classified: u32, hdmi: u32) {
        let active = present & ((self.connected & !classified) | hdmi);
        self.hotplug(self.connected ^ active);
        self.connected = active;
        // A failed publication and a failed clear must replay different
        // payloads. The selected record survives until a newer observation
        // supersedes it. Never replay a SET in the middle of a commit.
        self.retry_pending(u32::MAX);
    }

    /// Replay only a requested, unpinned slot. A topology probe may
    /// include failed clears as well as still-connected displays.
    pub fn retry_pending(&mut self, mask: u32) {
        let mut retry = self.retry & mask;
        while retry != 0 {
            let id = retry.isolate_lowest_one();
            if self.pins[retry.trailing_zeros() as usize] == 0 {
                self.ready |= id;
                self.retry &= !id;
            }
            retry &= retry - 1;
        }
    }

    /// Only DRM supplies the effective EDID. A topology change between
    /// the physical read and the override selection invalidates the sample,
    /// even if a different monitor now occupies the same display ID.
    pub fn edid(&mut self, id: u32, bytes: &[u8], core_class: u32, generation: u64) -> bool {
        if !id.is_power_of_two() {
            return true;
        }
        let i = id.trailing_zeros() as usize;
        if self.generation[i] != generation {
            return false;
        }
        if self.connected & id == 0 {
            return true;
        }
        self.generation[i] = generation.wrapping_add(1);
        let mut sink = hdmi_sink(bytes, core_class);
        // Keep a valid EDID with no TMDS byte distinct from a hotplug
        // clear, even when both send zero caps to RM. Publish the same
        // effective limit for discovery and, after SET, programming.
        if sink.link.max_tmds_mhz == 0 && super::modes::edid_base_block_valid(bytes) {
            sink.link.max_tmds_mhz = HdmiLink::DEFAULT_TMDS_MHZ;
        }
        // A routine reprobe must not risk the active link on a redundant
        // SET. As in R580 ReadAndApplyEdidEvo, skip an unchanged record.
        // Compare all derived fields (SD-2119). Hotplug and failed SETs
        // clear confirmation, so even an identical sample is then sent.
        if self.confirmed & id == 0 || self.sinks[i] != sink {
            self.stage(id, sink);
        }
        true
    }

    /// Validate the complete request before changing any head. A commit
    /// that raced a newer sample can retry once the previous users drain.
    pub fn hold(&mut self, mask: u32, acquire: bool, probed: bool) -> i32 {
        if acquire {
            let gone = if probed { !self.connected } else { 0 };
            if mask & (self.deferred | self.revoked | gone) != 0 {
                return EBUSY;
            }
        }
        let mut bits = mask;
        while bits != 0 {
            let count = self.pins[bits.trailing_zeros() as usize];
            if (acquire && count == u32::MAX) || (!acquire && count == 0) {
                return EINVAL;
            }
            bits &= bits - 1;
        }
        bits = mask;
        while bits != 0 {
            let count = &mut self.pins[bits.trailing_zeros() as usize];
            if acquire {
                *count += 1;
            } else {
                *count -= 1;
                if *count == 0 {
                    let id = bits.isolate_lowest_one();
                    self.ready |= self.deferred & id;
                    self.deferred &= !id;
                    self.revoked &= !id;
                }
            }
            bits &= bits - 1;
        }
        0
    }

    /// Only a confirmed SET may enable FRL, deep colour or a higher
    /// TMDS rate. Keep the full selected payload for a later retry.
    pub fn finish(&mut self, id: u32, accepted: bool) -> HdmiLink {
        if !id.is_power_of_two() || self.ready & id == 0 {
            return HdmiLink::default();
        }
        self.ready &= !id;
        let link = self.sinks[id.trailing_zeros() as usize].link;
        if accepted {
            self.confirmed |= self.connected & id;
            return link;
        }
        self.retry |= id;
        // A refused SET cannot raise a lower EDID limit to the
        // empty slot's 340 MHz default (stock divergence SD-2119).
        if (1..HdmiLink::DEFAULT_TMDS_MHZ).contains(&link.max_tmds_mhz) {
            HdmiLink {
                max_tmds_mhz: link.max_tmds_mhz,
                max_frl_rate: 0,
                flags: HdmiLink::SET_PENDING,
            }
        } else {
            HdmiLink::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_bit_tmds_must_fit_both_the_source_and_the_sink() {
        let mut link = HdmiLink {
            max_tmds_mhz: 600,
            max_frl_rate: 0,
            flags: HdmiLink::DC30,
        };
        for core in [0xc67d, 0xc77d, 0xc97d, 0xca7d, 0xcb7d, 0xcc7d] {
            assert_eq!(link.output(core, 324_000, true, None).bpc, 10);
            assert_eq!(link.output(core, 324_001, true, None).bpc, 8);
        }
        // Earlier cores have no extra limit. Keep the 4/5 TMDS budget.
        assert_eq!(link.output(0xc57d, 480_000, true, None).bpc, 10);
        assert_eq!(link.output(0xc57d, 480_001, true, None).bpc, 8);
        link.max_tmds_mhz = 340;
        assert_eq!(link.output(0xc67d, 272_000, true, None).bpc, 10);
        assert_eq!(link.output(0xc67d, 272_001, true, None).bpc, 8);
    }

    #[test]
    fn three_lane_links_use_blanking_and_the_sink_limit() {
        let mut link = HdmiLink {
            max_tmds_mhz: 340,
            max_frl_rate: 2,
            flags: HdmiLink::DC30,
        };
        // Same pixel clock, different horizontal blanking. R580
        // _nv002453kms checks both audio and video on each attempt.
        let rate = |t| {
            link.output(0xc67d, 340_001, false, Some((3840, t)))
                .frl_rate
        };
        assert_eq!(rate(4400), 1);
        assert_eq!(rate(4000), 2);
        let uhd = Some((3840, 4400));
        let out = link.output(0xc67d, 593_410, true, uhd);
        assert_eq!((out.bpc, out.frl_rate), (8, 2));
        link.max_frl_rate = 1;
        assert_eq!(
            link.output(0xc67d, 593_410, false, uhd),
            HdmiOutput::default()
        );
        link.max_frl_rate = 6;
        assert_eq!(link.output(0xc67d, 593_410, true, uhd).frl_rate, 3);
        assert_eq!(
            link.output(0xc67d, 593_410, true, Some((3840, 3840))).bpc,
            0
        );
        // No uncompressed RGB8 solution for VIC 199, even at FRL6.
        let wide = Some((7680, 9000));
        assert_eq!(link.output(0xc67d, 1_800_000, false, wide).frl_rate, 6);
        assert_eq!(
            link.output(0xc67d, 2_373_620, true, wide),
            HdmiOutput::default()
        );
    }

    #[test]
    fn route_survives_reprobes_but_not_a_replacement_on_the_same_id() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(3, 3, 3);
        let route = sinks.route[0];
        let first = sinks.generation[0];
        assert!(sinks.edid(1, &[], 0xc67d, first));
        assert!(sinks.edid(1, &[], 0xc67d, sinks.generation[0]));
        sinks.probe(3, 3, 3);
        sinks.hotplug(2);
        assert_ne!(sinks.generation[0], first);
        assert_eq!(sinks.route[0], route);
        sinks.hotplug(1);
        assert_ne!(sinks.route[0], route);
        let replacement = sinks.route[0];
        sinks.probe(3, 3, 2);
        assert_ne!(sinks.route[0], replacement);
    }

    #[test]
    fn hotplug_after_an_edid_change_revokes_every_existing_hold() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(1, 1, 1);
        assert_eq!(sinks.hold(1, true, true), 0);
        assert_eq!(sinks.hold(1, true, true), 0);
        assert!(sinks.edid(1, &[], 0xc67d, sinks.generation[0]));
        assert_eq!((sinks.deferred, sinks.revoked), (1, 0));
        sinks.hotplug(1);
        assert!(sinks.edid(1, &[], 0xc67d, sinks.generation[0]));
        assert_eq!(sinks.hold(1, false, true), 0);
        assert_eq!((sinks.deferred, sinks.revoked), (1, 1));
        assert_eq!(sinks.hold(1, true, true), EBUSY);
        assert_eq!(sinks.hold(1, false, true), 0);
        assert_eq!((sinks.deferred, sinks.revoked), (0, 0));
        assert_eq!(sinks.ready, 1);
    }

    #[test]
    fn held_displays_retire_independently_on_the_last_release() {
        let mut sinks = HdmiSinks::default();
        const A: u32 = 1;
        const B: u32 = 1 << 31;
        sinks.probe(A | B, A | B, A | B);
        assert_eq!(sinks.hold(A | B, true, true), 0);
        assert_eq!(sinks.hold(B, true, true), 0);
        sinks.probe(A | B, A, A);
        assert_eq!(sinks.connected, A | B);
        sinks.probe(0, 0, 0);
        assert_eq!(sinks.ready, 0);
        assert_eq!(sinks.hold(A | B, false, true), 0);
        assert_eq!(sinks.ready, A);
        assert_eq!(sinks.finish(A, true), HdmiLink::default());
        assert_eq!(sinks.hold(B, false, true), 0);
        assert_eq!(sinks.ready, B);
        sinks.finish(B, false);
        sinks.probe(0, 0, 0);
        assert_eq!(sinks.ready, B);
        sinks.finish(B, true);
        sinks.probe(0, 0, 0);
        assert_eq!(sinks.ready | sinks.deferred | sinks.retry, 0);
    }

    #[test]
    fn edid_samples_expire_only_for_the_changed_slot() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(3, 3, 3);
        let [a, b, ..] = sinks.generation;
        sinks.probe(2, 3, 3);
        sinks.probe(3, 3, 3);
        assert!(sinks.edid(2, &[], 0xc67d, b));
        assert!(!sinks.edid(2, &[], 0xc67d, b));
        assert!(!sinks.edid(1, &[], 0xc67d, a));
        assert!(sinks.edid(1, &[], 0xc67d, sinks.generation[0]));
    }

    #[test]
    fn only_a_confirmed_sample_on_the_same_connection_can_skip_set() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(1, 1, 1);
        let sample = |s: &mut HdmiSinks| s.edid(1, &[], 0xc67d, s.generation[0]);
        assert!(sample(&mut sinks));
        assert_eq!(sinks.ready, 1);
        sinks.finish(1, true);
        let generation = sinks.generation[0];
        assert!(sample(&mut sinks));
        assert!(!sinks.edid(1, &[], 0xc67d, generation));
        assert_eq!(sinks.ready | sinks.retry | sinks.deferred, 0);
        assert_eq!(sinks.confirmed, 1);

        sinks.hotplug(1);
        assert!(sample(&mut sinks));
        assert_eq!(sinks.ready, 1);
        sinks.finish(1, false);
        assert_eq!(sinks.retry, 1);
        assert!(sample(&mut sinks));
        assert_eq!(sinks.ready, 1);
        assert_eq!(sinks.retry | sinks.confirmed, 0);
        sinks.finish(1, true);
        assert_eq!(sinks.confirmed, 1);
    }

    #[test]
    fn same_id_hotplug_revokes_the_pin_and_expires_only_that_edid() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(3, 3, 3);
        let [a, b, ..] = sinks.generation;
        assert_eq!(sinks.hold(1, true, true), 0);
        sinks.hotplug(1);
        assert!(!sinks.edid(1, &[], 0xc67d, a));
        assert!(sinks.edid(2, &[], 0xc67d, b));
        assert_eq!(sinks.deferred, 1);
        assert_eq!(sinks.revoked, 1);
        assert_eq!(sinks.ready, 2);
        assert_eq!(sinks.hold(1, false, true), 0);
        assert_eq!(sinks.revoked, 0);
        assert_eq!(sinks.ready, 3);
    }

    #[test]
    fn refused_set_cannot_replace_frl_with_over_limit_tmds() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(1, 1, 1);
        // Synthetic link: discovery needs FRL even below 340 MHz.
        let sink = HdmiSink {
            caps: 12, // SCDC and FRL1
            link: HdmiLink {
                max_tmds_mhz: 165,
                max_frl_rate: 1,
                flags: 0,
            },
        };
        let line = Some((3840, 4400));
        assert_eq!(sink.link.output(0xc67d, 297_000, false, line).frl_rate, 1);
        sinks.stage(1, sink);
        let fallback = sinks.finish(1, false);
        assert_eq!(
            fallback.output(0xc67d, 297_000, false, line),
            HdmiOutput::default()
        );
        assert_eq!(fallback.output(0xc67d, 165_000, false, line).bpc, 8);
        assert_eq!(sinks.sinks[0], sink);
        sinks.retry_pending(1);
        assert_eq!(sinks.finish(1, true), sink.link);
    }

    #[test]
    fn retries_do_not_resurrect_a_replaced_or_unplugged_sink() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(7, 7, 7);
        let sink = HdmiSink {
            caps: 5,
            link: HdmiLink {
                max_tmds_mhz: 600,
                ..Default::default()
            },
        };
        for id in [1, 2, 4] {
            sinks.stage(id, sink);
            assert_eq!(sinks.finish(id, false), HdmiLink::default());
        }
        assert_eq!(sinks.hold(1, true, true), 0);
        // Retry only the requested, unpinned display. A failed
        // attempt must leave both the omitted and held slots intact.
        sinks.retry_pending(1 | 2);
        assert_eq!((sinks.ready, sinks.retry), (2, 1 | 4));
        assert_eq!(sinks.finish(2, false), HdmiLink::default());
        assert_eq!(sinks.retry, 7);
        sinks.hotplug(2);
        sinks.probe(3, 7, 7);
        assert_eq!(sinks.ready, 6);
        for id in [2, 4] {
            assert_eq!(sinks.finish(id, true), HdmiLink::default());
        }
        assert_eq!(sinks.hold(1, false, true), 0);
        sinks.probe(3, 3, 3);
        assert_eq!(sinks.ready, 1);
        assert_eq!(sinks.finish(1, true), sink.link);
        assert_eq!(sinks.retry, 0);
    }

    #[test]
    fn failed_multi_display_requests_do_not_change_any_hold() {
        let mut sinks = HdmiSinks::default();
        sinks.probe(3, 3, 3);
        assert_eq!(sinks.hold(5, true, true), EBUSY);
        assert_eq!(sinks.pins[0], 0);
        assert_eq!(sinks.hold(1, true, true), 0);
        assert_eq!(sinks.hold(3, false, true), EINVAL);
        assert_eq!(sinks.pins[0], 1);
        sinks.pins[1] = u32::MAX;
        assert_eq!(sinks.hold(3, true, true), EINVAL);
        assert_eq!(sinks.pins[0], 1);
        assert_eq!(sinks.pins[1], u32::MAX);
    }
}
