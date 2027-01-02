#[test]
fn gp104_mc_baseline_survives_unbind_by_silicon_uuid() {
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static PINS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn pin_put() {
        PINS.fetch_sub(1, Ordering::AcqRel);
    }
    struct Cleanup([u8; 16], u32);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for _ in 0..4 {
                let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
                clear_retained_gp104_mc_baseline_with_hooks(
                    self.0, self.1, pair_gen, true, pin_put,
                );
            }
        }
    }
    let _lock = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    PINS.store(0, Ordering::Release);
    let (uuid_a, uuid_b) = ([0x11u8; 16], [0x22u8; 16]);
    let boot0 = 0x1340_00a1;
    let _cleanup = Cleanup(uuid_a, boot0);
    let pair1 = (u64::from(0x1c6c_f1e1u32) << 32) | 0x7121;
    let pair2 = (u64::from(0x1c6c_f3e1u32) << 32) | 0x1c6c_f1e1;
    let noop = (u64::from(0x7121u32) << 32) | 0x7121;
    assert!(!reserve_gp104_mc_slot_with_hooks([0u8; 16], boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(None, boot0, noop, 0, false));
    assert!(!retain_gp104_mc_baseline_for_identity(None, boot0, pair1, 0, false));
    assert!(!retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    // Owner A reserves; successor B reuses the same slot before A hands off.
    // B's unused release must keep A's reservation alive so A can still retain.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert!(has_any_retained_gp104_mc_baseline());
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    assert!(has_any_retained_gp104_mc_baseline());
    assert_eq!(load_retained_gp104_mc_baseline(uuid_b, boot0), None);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    // Unused release must never drop a non-zero retained baseline.
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    // Unposted mutation marks only its own toggled bits as requiring reset evidence; a
    // clear Devinit word retires the older posted toggles from `pair1` while preserving
    // the unposted toggle from `pair2`.
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, true));
    let merged = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    let merged_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let merged_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    assert_eq!((merged as u32, (merged >> 32) as u32), (0x7121, 0x1c6c_f3e1));
    let after_mixed = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    )
    .unwrap();
    assert_eq!((after_mixed.0 as u32, (after_mixed.0 >> 32) as u32), (0x1c6c_f1e1, 0x1c6c_f3e1));
    assert_eq!(after_mixed.0, pair2);
    assert!(after_mixed.1);
    assert!(after_mixed.2 > merged_gen);
    assert_eq!(after_mixed.3, merged_mut_gen);
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, after_mixed.2, false, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // A posted baseline (reset_evidence_required = false) is retired on a
    // verified clear Devinit word and releases its pin once no reservation remains.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some((0, current_gp104_mc_pair_gen())),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Clearing a baseline while another lease holds a reservation preserves the slot.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let pair1_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, pair1_gen, true, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert!(has_any_retained_gp104_mc_baseline());
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Interleaving 1: successor reserves before predecessor publishes its failed-restore
    // pair. When successor restores only its own change and clears with `claimed_gen = 0`,
    // predecessor's pair, reset-evidence flag, and module pin must survive until a later
    // binding claims and clears the published generation.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put)); // pred
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put)); // succ (claimed_gen=0)
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, true));
    let pred_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let pred_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put); // pred handoff ref release
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, 0, true, pin_put); // succ clear
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some((0, current_gp104_mc_pair_gen())),
            pin_put,
        ),
        Some((pair1, true, pred_gen, pred_mut_gen))
    );
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    // Interleaving 2: a stale non-zero claimed_gen must not wipe a newer published pair
    // or its reset-evidence upgrade.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, true));
    let newer_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let newer_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    assert_ne!(newer_gen, pred_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, pred_gen, false, pin_put);
    let merged2 = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some((0, current_gp104_mc_pair_gen())),
            pin_put,
        ),
        Some((merged2, true, newer_gen, newer_mut_gen))
    );
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, newer_gen, true, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Clean pre-reserved slot releases its pin cleanly when unused.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // B1: the probe-time UUID read failed, so a retained posted pair from a failed open was
    // not reconciled at probe. A verified cold reset observed before POST is latched, and
    // POST then sets DEVINIT_COMPLETED. Reserve-time reconciliation must use the pre-POST
    // word and retire the pair rather than merge it into the new baseline.
    let devinit_completed = nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT;
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let pre_post_after_pair1 = (0, current_gp104_mc_pair_gen());
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(
                Some(pre_post_after_pair1),
                Some((devinit_completed, current_gp104_mc_pair_gen())),
            ),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Without a pre-POST observation the live word is used, so a POSTed word keeps the pair.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let keep_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let keep_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(
                None,
                Some((devinit_completed, current_gp104_mc_pair_gen())),
            ),
            pin_put,
        ),
        Some((pair1, false, keep_gen, keep_mut_gen))
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, keep_gen, true, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Probe-imported MC baseline with inconclusive Devinit read: a later None word
    // preserves both local and retained state; a verified cold reset retires a posted pair
    // and preserves one requiring reset evidence; a non-cold-reset word with no retained
    // slot does not clear local state without reset evidence.
    let baseline = AtomicU64::new(pair1);
    let reset_ev_flag = AtomicBool::new(false);
    let inconclusive = AtomicBool::new(true);
    let claimed_gen = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen_only = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);
    let test_owner_gen = NEXT_GP104_OWNER_GEN.fetch_add(1, Ordering::Relaxed);
    let slot_reserved = AtomicBool::new(false);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let gen1 = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    claimed_gen.store(gen1, Ordering::Release);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        None,
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair1);
    assert!(inconclusive.load(Ordering::Acquire));
    assert_eq!(claimed_gen.load(Ordering::Acquire), gen1);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Same path when `reset_evidence_required` is true: both copies survive, flag clears.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, true));
    let gen2 = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    baseline.store(pair2, Ordering::Release);
    claimed_gen.store(gen2, Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair2);
    assert_eq!(claimed_gen.load(Ordering::Acquire), gen2);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair2));
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, gen2, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // No retained slot + POSTed word: local baseline is preserved, inconclusive clears.
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((devinit_completed, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair1);
    assert!(!inconclusive.load(Ordering::Acquire));
    // Between a cold POST and MC reservation, check_or_claim_gp104_recovery sees the
    // live POST-completed word while gp104_pre_post_devinit holds the latched cold word (0)
    // captured after `pair1` was published. Passing gp104_mc_reconcile_devinit_word must
    // retire the posted pair rather than keep it and clear inconclusive.
    baseline.store(pair1, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let gen3 = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    claimed_gen.store(gen3, Ordering::Release);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    let pre_post = (0, current_gp104_mc_pair_gen());
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        gp104_mc_reconcile_devinit_word(
            Some(pre_post),
            Some((devinit_completed, current_gp104_mc_pair_gen())),
        ),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Item 1 regression: A imports G (local_dirty = false), B restores and clears G
    // (both slot-freed and slot-reused-by-C cases), then A closes without failing (-5)
    // or republishing obsolete G.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let gen_a = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    // Sub-case 1a: B clears and frees the slot completely before A closes.
    baseline.store(pair1, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    claimed_gen.store(gen_a, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    slot_reserved.store(false, Ordering::Release);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, gen_a, false, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Sub-case 1b: C reserves the freed slot (empty pair) before A closes; A must not
    // republish obsolete pair1 into C's slot.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    baseline.store(pair1, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    claimed_gen.store(gen_a, Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Local mutation (local_dirty = true) still refuses to drop without a slot (-5),
    // keeping its local fields intact for cleanup retry, and hands off once reserved.
    baseline.store(pair2, Ordering::Release);
    local_dirty.store(true, Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    local_pair.store(pair2, Ordering::Release);
    local_mut_gen_only.store(0, Ordering::Release);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    local_reset_ev_bits.store((pair2 as u32) ^ ((pair2 >> 32) as u32), Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Err(-5)
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair2);
    assert!(local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), pair2);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    slot_reserved.store(true, Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert!(!local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), 0);
    assert!(!slot_reserved.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair2));
    let dirty_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, dirty_gen, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Item 2 regression: stale imported baseline + newer retained pair_gen must update
    // baseline, claimed_gen, and reset_evidence_required together while clearing inconclusive;
    // locally dirty obligations must never be overwritten or cleared by reconciliation.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, true));
    let old_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let old_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, false));
    let fresh_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let fresh_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    let fresh_pair = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert!(fresh_gen > old_gen);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(old_gen, Ordering::Release);
    local_mut_gen.store(old_mut_gen, Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((devinit_completed, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), fresh_pair);
    assert_eq!(claimed_gen.load(Ordering::Acquire), fresh_gen);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), fresh_mut_gen);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    // Now clear and publish a brand-new posted pair (reset_ev = false) with newer gen;
    // stale imported reset_ev = true must refresh to false alongside baseline and claimed_gen.
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, fresh_gen, false, pin_put);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, false));
    let posted_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let posted_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((devinit_completed, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair2);
    assert_eq!(claimed_gen.load(Ordering::Acquire), posted_gen);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), posted_mut_gen);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    // Locally dirty baseline must not be overwritten when a newer retained pair exists,
    // nor cleared on a cold-reset word when no retained slot exists.
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(old_gen, Ordering::Release);
    local_mut_gen.store(old_mut_gen, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(true, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((devinit_completed, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair1);
    assert_eq!(claimed_gen.load(Ordering::Acquire), old_gen);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), old_mut_gen);
    assert!(local_dirty.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, posted_gen, false, pin_put);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair1);
    assert!(local_dirty.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Item 3 regression: a cached pre-POST cold-reset word latched BEFORE pair_later was
    // published must NOT retire pair_later, even when live reports POST completed.
    let stale_pre_post = (0, current_gp104_mc_pair_gen());
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let later_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let later_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    assert!(later_gen > stale_pre_post.1);
    assert!(later_mut_gen > stale_pre_post.1);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(
                Some(stale_pre_post),
                Some((devinit_completed, current_gp104_mc_pair_gen())),
            ),
            pin_put,
        ),
        Some((pair1, false, later_gen, later_mut_gen))
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(pair1));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    // Local imported baseline with claimed_gen/mut_gen > stale_pre_post.1 must also survive
    // when the retained slot is absent.
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(later_gen, Ordering::Release);
    local_mut_gen.store(later_mut_gen, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some(stale_pre_post),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), pair1);
    assert_eq!(claimed_gen.load(Ordering::Acquire), later_gen);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), later_mut_gen);
    // A newer live cold-reset word overrides the stale pre-POST cold word and retires later_gen.
    let newer_live_cold = (0, current_gp104_mc_pair_gen());
    assert!(newer_live_cold.1 >= later_mut_gen);
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(Some(stale_pre_post), Some(newer_live_cold)),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Grok regression: a cached POST-complete pre_post word must NOT override a newer live
    // verified cold-reset word.
    let cached_posted = (devinit_completed, current_gp104_mc_pair_gen());
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let posted_pair_mut = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    let later_cold = (0, current_gp104_mc_pair_gen());
    assert!(later_cold.1 > cached_posted.1);
    assert!(later_cold.1 >= posted_pair_mut);
    assert_eq!(
        gp104_mc_reconcile_devinit_word(Some(cached_posted), Some(later_cold)),
        Some(later_cold)
    );
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(Some(cached_posted), Some(later_cold)),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Equal-generation cached POST-complete word must NOT mask a later live verified
    // cold-reset word (register reads do not advance the MC publication generation counter).
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let eq_gen = current_gp104_mc_pair_gen();
    let eq_cached_posted = (devinit_completed, eq_gen);
    let eq_live_cold = (0, eq_gen);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(
        gp104_mc_reconcile_devinit_word(Some(eq_cached_posted), Some(eq_live_cold)),
        Some(eq_live_cold)
    );
    assert_eq!(
        gp104_mc_reconcile_devinit_word(Some(eq_live_cold), Some(eq_cached_posted)),
        Some(eq_live_cold)
    );
    assert_eq!(
        gp104_mc_reconcile_devinit_word(Some(eq_live_cold), Some(eq_live_cold)),
        Some(eq_live_cold)
    );
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            gp104_mc_reconcile_devinit_word(Some(eq_cached_posted), Some(eq_live_cold)),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Review regression (conclusive probe import + newer retained publication):
    // reserve-time reconciliation must inspect retained state even when probe_inconclusive
    // is false whenever local_baseline is nonzero and local_dirty is false, refreshing
    // pair, claimed_gen, mut_gen, and reset_evidence_required together (even if devinit
    // is unreadable), while leaving locally dirty pairs untouched.
    assert!(should_reconcile_gp104_mc_on_reserve(false, false, pair1, false));
    assert!(should_reconcile_gp104_mc_on_reserve(false, true, pair1, false));
    assert!(!should_reconcile_gp104_mc_on_reserve(false, false, 0, false));
    assert!(!should_reconcile_gp104_mc_on_reserve(false, true, pair1, true));
    assert!(should_reconcile_gp104_mc_on_reserve(false, true, 0, true));
    assert!(should_reconcile_gp104_mc_on_reserve(true, false, pair1, true));
    // Imported baseline must be cleared when a peer restores and clears the last retained slot.
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(1, Ordering::Release);
    local_mut_gen.store(1, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    inconclusive.store(false, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        None,
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair1, 0, false));
    let conc_gen1 = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let conc_mut1 = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(conc_gen1, Ordering::Release);
    local_mut_gen.store(conc_mut1, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    inconclusive.store(false, Ordering::Release);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid_a), boot0, pair2, 0, true));
    let conc_gen2 = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let conc_mut2 = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    let conc_pair2 = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert!(should_reconcile_gp104_mc_on_reserve(
        inconclusive.load(Ordering::Acquire),
        has_any_retained_gp104_mc_baseline(),
        baseline.load(Ordering::Acquire),
        local_dirty.load(Ordering::Acquire),
    ));
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        None,
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), conc_pair2);
    assert_eq!(claimed_gen.load(Ordering::Acquire), conc_gen2);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), conc_mut2);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    // Clean up retained slot.
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, conc_gen2, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Review regression (mutate -> observe cold reset -> publish -> reserve):
    // a pre-reset mutation published after a cold-reset observation must still be retired
    // by comparing `mut_gen <= obs_gen`, so teardown targets the post-reset baseline.
    let pre_reset_pair = (u64::from(0x1c6c_f1e1u32) << 32) | 0x7121;
    let post_reset_pair = (u64::from(0x1c6c_f1e1u32) << 32) | 0x6121;
    let pre_mut_gen = next_gp104_mc_pair_gen();
    let cold_obs_after_pre_mut = (0, current_gp104_mc_pair_gen());
    assert!(pre_mut_gen <= cold_obs_after_pre_mut.1);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    baseline.store(pre_reset_pair, Ordering::Release);
    local_dirty.store(true, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_mut_gen.store(pre_mut_gen, Ordering::Release);
    local_pair.store(pre_reset_pair, Ordering::Release);
    local_mut_gen_only.store(pre_mut_gen, Ordering::Release);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    local_reset_ev_bits.store(0, Ordering::Release);
    slot_reserved.store(true, Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    let late_publish_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    assert!(late_publish_pair_gen > cold_obs_after_pre_mut.1);
    assert_eq!(load_retained_gp104_mc_mut_gen(uuid_a, boot0), Some(pre_mut_gen));
    // Reserve-time reconciliation retires the late-published pre-reset pair.
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some(cold_obs_after_pre_mut),
            pin_put,
        ),
        None
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Post-reset baseline stands alone as teardown target (no merge with pre-reset 0x7121).
    let merged_post = merge_gp104_mc_pair(
        0,
        post_reset_pair as u32,
        (post_reset_pair >> 32) as u32,
    );
    assert_eq!(merged_post, post_reset_pair);
    // Merging pairs in one slot preserves the newest mutation generation on post-reset bits
    // while retiring pre-reset-only toggle bits merged before reconciliation.
    let older_mut = next_gp104_mc_pair_gen();
    let obs_between = (0, current_gp104_mc_pair_gen());
    let newer_mut = next_gp104_mc_pair_gen();
    assert!(older_mut <= obs_between.1 && obs_between.1 < newer_mut);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        post_reset_pair,
        newer_mut,
        false,
    ));
    let first_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        pair2,
        older_mut,
        false,
    ));
    let second_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    assert!(second_pair_gen > first_pair_gen);
    assert_eq!(load_retained_gp104_mc_mut_gen(uuid_a, boot0), Some(newer_mut));
    let combined = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert_ne!(combined, post_reset_pair);
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    let (reconciled_pair, reconciled_ev, reconciled_gen, reconciled_mut) =
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some(obs_between),
            pin_put,
        )
        .unwrap();
    // `pair2`'s pre-reset-only bit is retired while `post_reset_pair`'s bits and `newer_mut` survive.
    let post_toggle = (post_reset_pair as u32) ^ ((post_reset_pair >> 32) as u32);
    let reconciled_toggle = (reconciled_pair as u32) ^ ((reconciled_pair >> 32) as u32);
    assert_eq!(reconciled_toggle, post_toggle);
    assert!(!reconciled_ev);
    assert!(reconciled_gen > second_pair_gen);
    assert_eq!(reconciled_mut, newer_mut);
    // Claim/clear matching still uses the refreshed `pair_gen`.
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, first_pair_gen, false, pin_put);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, second_pair_gen, false, pin_put);
    assert_eq!(
        load_retained_gp104_mc_baseline(uuid_a, boot0),
        Some(reconciled_pair)
    );
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, reconciled_gen, false, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Review regression (empty reserved slot -> observe cold reset -> publish new pair ->
    // late pre-reset handoff): a verified cold reset recorded against a reserved-but-empty
    // slot must prevent the old binding's late handoff from merging pre-reset toggles (such
    // as PGRAPH) into the new post-reset pair, while preserving post-reset changes and
    // baselines that still require reset evidence.
    let pgraph_bit = nv_rs_core::gpu::legacy_hal::pre_gsp_boot::NV_PMC_ENABLE_PGRAPH;
    assert_ne!(pgraph_bit, 0);
    let old_pgraph_saved = 0x7121u32 & !pgraph_bit;
    let loaded_with_pgraph = 0x1c6c_f1e1u32 | pgraph_bit;
    let new_pgraph_saved = 0x7121u32 | pgraph_bit;
    let old_pair = (u64::from(loaded_with_pgraph) << 32) | u64::from(old_pgraph_saved);
    let new_pair = (u64::from(loaded_with_pgraph) << 32) | u64::from(new_pgraph_saved);
    // Old binding holds a reserved, empty slot with a pre-reset dirty PGRAPH toggle.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0), Some(0));
    let old_pre_reset_mut = next_gp104_mc_pair_gen();
    // Successor observes a verified cold reset while the matching slot is reserved & empty.
    let reset_obs = (0, current_gp104_mc_pair_gen());
    assert!(old_pre_reset_mut <= reset_obs.1);
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some(reset_obs),
            pin_put,
        ),
        None
    );
    assert_eq!(
        load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0),
        Some(reset_obs.1)
    );
    // A non-cold-reset word must not lower or advance verified_reset_gen.
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some((devinit_completed, current_gp104_mc_pair_gen())),
            pin_put,
        ),
        None
    );
    assert_eq!(
        load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0),
        Some(reset_obs.1)
    );
    // Successor reserves and publishes a post-reset pair that did NOT toggle PGRAPH.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    let new_post_reset_mut = next_gp104_mc_pair_gen();
    assert!(new_post_reset_mut > reset_obs.1);
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        new_pair,
        new_post_reset_mut,
        false,
    ));
    let new_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), Some(new_pair));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    // Old binding finally closes and attempts to hand off its pre-reset dirty PGRAPH pair.
    baseline.store(old_pair, Ordering::Release);
    local_dirty.store(true, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_mut_gen.store(old_pre_reset_mut, Ordering::Release);
    local_pair.store(old_pair, Ordering::Release);
    local_mut_gen_only.store(old_pre_reset_mut, Ordering::Release);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    local_reset_ev_bits.store(0, Ordering::Release);
    claimed_gen.store(0, Ordering::Release);
    slot_reserved.store(true, Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert!(!local_dirty.load(Ordering::Acquire));
    assert!(!slot_reserved.load(Ordering::Acquire));
    // The pre-reset PGRAPH toggle was discarded; restore leaves PGRAPH set.
    let retained_after_late = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert_eq!(retained_after_late, new_pair);
    assert_eq!(load_retained_gp104_mc_gen(uuid_a, boot0), Some(new_pair_gen));
    let saved_after = retained_after_late as u32;
    let loaded_after = (retained_after_late >> 32) as u32;
    let toggled_after = loaded_after ^ saved_after;
    let restored_pmc = (loaded_after & !toggled_after) | (saved_after & toggled_after);
    assert_eq!(restored_pmc & pgraph_bit, pgraph_bit);
    // A post-reset change (mut_gen > reset_obs.1) MUST still be preserved and merged.
    let post_extra_bit = 0x0000_0100u32;
    assert_ne!(loaded_with_pgraph & post_extra_bit, 0);
    let post_extra_pair = (u64::from(loaded_with_pgraph) << 32)
        | u64::from(loaded_with_pgraph & !post_extra_bit);
    let post_extra_mut = next_gp104_mc_pair_gen();
    assert!(post_extra_mut > reset_obs.1);
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        post_extra_pair,
        post_extra_mut,
        false,
    ));
    let after_post_extra = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert_eq!((after_post_extra as u32) & post_extra_bit, 0);
    assert_eq!((after_post_extra as u32) & pgraph_bit, pgraph_bit);
    // A baseline that still requires reset evidence MUST be preserved even if mut_gen <= reset_obs.1.
    let ev_bit = 0x0000_0020u32;
    assert_ne!(loaded_with_pgraph & ev_bit, 0);
    let ev_pair = (u64::from(loaded_with_pgraph) << 32)
        | u64::from(loaded_with_pgraph & !ev_bit);
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        ev_pair,
        old_pre_reset_mut,
        true,
    ));
    let after_ev = load_retained_gp104_mc_baseline(uuid_a, boot0).unwrap();
    assert_eq!((after_ev as u32) & ev_bit, 0);
    assert_eq!((after_ev as u32) & pgraph_bit, pgraph_bit);
    let final_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    // A cold observation retires the proven posted toggles (`new_pair` and `post_extra_bit`)
    // independently while preserving only the unposted `ev_bit` toggle and its generation.
    let after_ev_reconcile = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    )
    .unwrap();
    let surviving_toggle = (after_ev_reconcile.0 as u32) ^ ((after_ev_reconcile.0 >> 32) as u32);
    assert_eq!(surviving_toggle, ev_bit);
    assert_eq!(after_ev_reconcile.0, ev_pair);
    assert!(after_ev_reconcile.1);
    assert!(after_ev_reconcile.2 > final_gen);
    assert_eq!(after_ev_reconcile.3, old_pre_reset_mut);
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        after_ev_reconcile.2,
        false,
        pin_put,
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Late pre-reset handoff against a still-empty reserved slot discards the stale pair,
    // frees the slot, and drops the module pin cleanly.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    let empty_pre_reset_mut = next_gp104_mc_pair_gen();
    let empty_reset_obs = (0, current_gp104_mc_pair_gen());
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid_a,
            boot0,
            Some(empty_reset_obs),
            pin_put,
        ),
        None
    );
    baseline.store(old_pair, Ordering::Release);
    local_dirty.store(true, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_mut_gen.store(empty_pre_reset_mut, Ordering::Release);
    local_pair.store(old_pair, Ordering::Release);
    local_mut_gen_only.store(empty_pre_reset_mut, Ordering::Release);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    local_reset_ev_bits.store(0, Ordering::Release);
    claimed_gen.store(0, Ordering::Release);
    slot_reserved.store(true, Ordering::Release);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Review regression: importing a posted toggle, recording a different unposted toggle,
    // and handing off after restore failure must NOT republish the imported toggle as local
    // or taint it with reset-evidence / newer generation; a cold observation must retire
    // only the proven imported toggle.
    let imported_bit = 0x0000_0400u32;
    let local_unposted_bit = 0x0000_0800u32;
    let imported_saved = 0x0000_7121u32;
    let imported_loaded = imported_saved | imported_bit;
    let imported_pair = (u64::from(imported_loaded) << 32) | u64::from(imported_saved);
    let unposted_saved = imported_loaded;
    let unposted_loaded = imported_loaded | local_unposted_bit;
    let unposted_pair = (u64::from(unposted_loaded) << 32) | u64::from(unposted_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    let imported_mut = next_gp104_mc_pair_gen();
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        imported_pair,
        imported_mut,
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_put);
    // Import into this binding (local_pair stays 0, local_dirty stays false).
    baseline.store(0, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    inconclusive.store(false, Ordering::Release);
    claimed_gen.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_mut_gen_only.store(0, Ordering::Release);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    local_reset_ev_bits.store(0, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        None,
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), imported_pair);
    assert!(!local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), 0);
    // Reserve and record a different local unposted toggle.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    slot_reserved.store(true, Ordering::Release);
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &local_mut_gen,
        &local_dirty,
        &local_pair,
        &local_mut_gen_only,
        &local_reset_ev_bits,
        test_owner_gen,
        unposted_saved,
        unposted_loaded,
        true,
    );
    let unposted_bit_idx = local_unposted_bit.trailing_zeros() as usize;
    let mut recorded_gens = [0u64; 32];
    assert!(load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    let unposted_mut = recorded_gens[unposted_bit_idx];
    assert!(unposted_mut > imported_mut);
    assert_eq!(
        (baseline.load(Ordering::Acquire) as u32)
            ^ ((baseline.load(Ordering::Acquire) >> 32) as u32),
        imported_bit | local_unposted_bit
    );
    assert_eq!(local_pair.load(Ordering::Acquire), unposted_pair);
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), local_unposted_bit);
    // Hand off on restore failure; only `local_pair` is merged into the retained slot.
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(local_pair.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen_only.load(Ordering::Acquire), 0);
    assert!(!load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), 0);
    assert!(!local_dirty.load(Ordering::Acquire));
    // A cold observation must retire only the proven imported toggle (`imported_bit`).
    let after_imp_retire = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        Some((0, current_gp104_mc_pair_gen())),
        pin_put,
    )
    .unwrap();
    let imp_surviving_toggle =
        (after_imp_retire.0 as u32) ^ ((after_imp_retire.0 >> 32) as u32);
    assert_eq!(imp_surviving_toggle, local_unposted_bit);
    assert_eq!(after_imp_retire.0, unposted_pair);
    assert!(after_imp_retire.1);
    assert_eq!(after_imp_retire.3, unposted_mut);
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        after_imp_retire.2,
        false,
        pin_put,
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Astra regression 1: separate local toggles on one binding must keep independent
    // per-bit generation and reset-evidence bits across handoff and cold-reset retirement.
    let local_posted_bit = 0x0000_0040u32;
    let local_posted_saved = loaded_with_pgraph & !local_posted_bit;
    let local_posted_loaded = loaded_with_pgraph;
    let local_unposted_2_bit = 0x0000_0080u32;
    let local_unposted_2_saved = loaded_with_pgraph & !local_unposted_2_bit;
    let local_unposted_2_loaded = loaded_with_pgraph;
    let local_unposted_2_pair =
        (u64::from(local_unposted_2_loaded) << 32) | u64::from(local_unposted_2_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, pin_get, pin_put));
    slot_reserved.store(true, Ordering::Release);
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &local_mut_gen,
        &local_dirty,
        &local_pair,
        &local_mut_gen_only,
        &local_reset_ev_bits,
        test_owner_gen,
        local_posted_saved,
        local_posted_loaded,
        false,
    );
    assert!(load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    let posted_bit_gen = recorded_gens[local_posted_bit.trailing_zeros() as usize];
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &local_mut_gen,
        &local_dirty,
        &local_pair,
        &local_mut_gen_only,
        &local_reset_ev_bits,
        test_owner_gen,
        local_unposted_2_saved,
        local_unposted_2_loaded,
        true,
    );
    assert!(load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    let unposted_2_bit_gen =
        recorded_gens[local_unposted_2_bit.trailing_zeros() as usize];
    assert!(unposted_2_bit_gen > posted_bit_gen);
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), local_unposted_2_bit);
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &local_mut_gen,
            &local_pair,
            &local_mut_gen_only,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            pin_get,
            pin_put,
        ),
        Ok(())
    );
    let after_sep_retire = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        Some((0, posted_bit_gen)),
        pin_put,
    )
    .unwrap();
    assert_eq!(after_sep_retire.0, local_unposted_2_pair);
    assert!(after_sep_retire.1);
    assert_eq!(after_sep_retire.3, unposted_2_bit_gen);
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        after_sep_retire.2,
        false,
        pin_put,
    );
    assert_eq!(load_retained_gp104_mc_baseline(uuid_a, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    // Astra regression 2: an imported baseline (claimed_gen != 0, local_dirty == false)
    // whose retained slot was cleared by a peer must be cleared even when the probe was
    // inconclusive and the follow-up observation is POST-complete.
    baseline.store(pair1, Ordering::Release);
    claimed_gen.store(later_gen, Ordering::Release);
    local_mut_gen.store(later_mut_gen, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    inconclusive.store(true, Ordering::Release);
    reconcile_gp104_mc_baseline_fields_with_hooks(
        &baseline,
        &reset_ev_flag,
        &inconclusive,
        &claimed_gen,
        &local_mut_gen,
        &local_dirty,
        uuid_a,
        boot0,
        Some((devinit_completed, current_gp104_mc_pair_gen())),
        pin_put,
    );
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert!(!inconclusive.load(Ordering::Acquire));
    assert_eq!(PINS.load(Ordering::Acquire), 0);
}

#[test]
fn gp104_local_mc_cold_reset_retires_eligible_toggles_before_next_load() {
    let uuid_a = [0x31u8; 16];
    let boot0 = 0x1340_00a1u32;
    let test_owner_gen = 0x9001u64;
    fn noop_get() -> bool {
        true
    }
    fn noop_put() {}
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
            clear_retained_gp104_mc_baseline_with_hooks(
                self.0, self.1, pair_gen, true, noop_put,
            );
        }
    }
    let _cleanup = Cleanup(uuid_a, boot0, test_owner_gen);
    let baseline = AtomicU64::new(0);
    let reset_ev_flag = AtomicBool::new(false);
    let claimed_gen = AtomicU64::new(0);
    let mut_gen_field = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);
    let mut recorded_gens = [0u64; 32];

    // Headless GP104 sequence: first load clears PDISP (0x4000_7121 -> 0x1c6c_f1e1),
    // restore fails leaving local pair dirty, cold reset occurs on same binding, and
    // next load changes 0x0000_7121 -> 0x1c6c_f1e1 -> teardown must target 0x0000_7121.
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x4000_7121,
        0x1c6c_f1e1,
        false,
    );
    let obs_after_first_load = current_gp104_mc_pair_gen();
    assert!(local_dirty.load(Ordering::Acquire));
    let retired = retire_local_gp104_mc_fields_on_cold_reset(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid_a),
        boot0,
        obs_after_first_load,
    );
    assert_eq!(retired, 0x4000_7121 ^ 0x1c6c_f1e1);
    assert!(!local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), 0);
    assert_eq!(local_mut_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), 0);
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(mut_gen_field.load(Ordering::Acquire), 0);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert!(!load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));

    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x0000_7121,
        0x1c6c_f1e1,
        false,
    );
    let next_raw = baseline.load(Ordering::Acquire);
    assert_eq!(next_raw as u32, 0x0000_7121);
    assert_eq!((next_raw >> 32) as u32, 0x1c6c_f1e1);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    baseline.store(0, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    mut_gen_field.store(0, Ordering::Release);
    local_reset_ev_bits.store(0, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);

    // Edge cases:
    // - bit_old (0x4000_0000): no reset evidence, gen <= obs_gen -> retired
    // - bit_ev (0x0000_0040): requires reset evidence, gen <= obs_gen -> kept
    // - bit_new (0x0000_0080): no reset evidence, gen > obs_gen -> kept
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x4000_7121,
        0x0000_7121,
        false,
    );
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x0000_7121,
        0x0000_7161,
        true,
    );
    let obs_gen = current_gp104_mc_pair_gen();
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x0000_7161,
        0x0000_71e1,
        false,
    );
    assert!(load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    let gen_new = recorded_gens[7];
    assert!(gen_new > obs_gen);

    let partial_retired = retire_local_gp104_mc_fields_on_cold_reset(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid_a),
        boot0,
        obs_gen,
    );
    assert_eq!(partial_retired, 0x4000_0000);
    assert!(local_dirty.load(Ordering::Acquire));
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), 0x0000_0040);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(local_mut_gen.load(Ordering::Acquire), gen_new);
    assert_eq!(mut_gen_field.load(Ordering::Acquire), gen_new);
    let surviving_local = local_pair.load(Ordering::Acquire);
    assert_eq!(surviving_local as u32, 0x0000_7121);
    assert_eq!((surviving_local >> 32) as u32, 0x0000_71e1);
    assert_eq!(baseline.load(Ordering::Acquire), surviving_local);
    assert!(load_local_gp104_mc_bit_gens(test_owner_gen, &mut recorded_gens));
    assert_eq!(recorded_gens[30], 0);
    assert_ne!(recorded_gens[6], 0);
    assert_eq!(recorded_gens[7], gen_new);
    clear_local_gp104_mc_bit_gens(test_owner_gen);

    // Edge case: imported baseline protected by reset evidence on the same bit as a
    // non-evidence local toggle must survive in `baseline`, `reset_ev_flag`, and `mut_gen`
    // while local state is cleared.
    let imp_saved = 0x4000_7121u32;
    let imp_loaded = 0x0000_7121u32;
    let imp_pair = (u64::from(imp_loaded) << 32) | u64::from(imp_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, noop_get, noop_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        imp_pair,
        current_gp104_mc_pair_gen(),
        true,
    ));
    let imp_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let imp_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    release_unused_gp104_mc_slot_with_hooks(uuid_a, boot0, noop_put);
    baseline.store(imp_pair, Ordering::Release);
    claimed_gen.store(imp_pair_gen, Ordering::Release);
    mut_gen_field.store(imp_mut_gen, Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    local_reset_ev_bits.store(0, Ordering::Release);
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        imp_saved,
        imp_loaded,
        false,
    );
    let pre_retire_mut_gen = mut_gen_field.load(Ordering::Acquire);
    let obs_after_local = current_gp104_mc_pair_gen();
    let retired_shared = retire_local_gp104_mc_fields_on_cold_reset(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid_a),
        boot0,
        obs_after_local,
    );
    assert_eq!(retired_shared, 0x4000_0000);
    assert!(!local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), 0);
    assert_eq!(baseline.load(Ordering::Acquire), imp_pair);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(mut_gen_field.load(Ordering::Acquire), pre_retire_mut_gen);
    assert!(pre_retire_mut_gen >= imp_mut_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, imp_pair_gen, false, noop_put);

    // Edge case: imported posted toggle (bit 30 PDISP, no reset evidence) must still be
    // retired from BOTH `baseline` and the retained slot on a cold reset even when a
    // different local toggle (0x40) requires reset evidence and `retire_mask` is 0; close
    // and a POST-complete rebind must import only `0x40`.
    let posted_saved = 0x5c6c_f1e1u32;
    let posted_loaded = 0x1c6c_f1e1u32;
    let posted_pair = (u64::from(posted_loaded) << 32) | u64::from(posted_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, noop_get, noop_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        posted_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    let posted_pair_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let posted_mut_gen = load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap();
    // Keep the slot reserved across the active binding so handoff merges into it on close.
    let inconclusive = AtomicBool::new(false);
    let slot_reserved = AtomicBool::new(true);
    baseline.store(posted_pair, Ordering::Release);
    claimed_gen.store(posted_pair_gen, Ordering::Release);
    mut_gen_field.store(posted_mut_gen, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    local_reset_ev_bits.store(0, Ordering::Release);
    let ev_saved = 0x1c6c_f1e1u32;
    let ev_loaded = 0x1c6c_f1a1u32;
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        ev_saved,
        ev_loaded,
        true,
    );
    let ev_mut_gen = local_mut_gen.load(Ordering::Acquire);
    let obs_after_ev = current_gp104_mc_pair_gen();
    let retired_posted = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid_a),
        boot0,
        obs_after_ev,
        noop_put,
    );
    let expected_ev_pair = (u64::from(ev_loaded) << 32) | u64::from(ev_saved);
    assert_eq!(retired_posted, 0);
    assert!(local_dirty.load(Ordering::Acquire));
    assert_eq!(local_pair.load(Ordering::Acquire), expected_ev_pair);
    assert_eq!(local_reset_ev_bits.load(Ordering::Acquire), 0x0000_0040);
    let after_base = baseline.load(Ordering::Acquire);
    assert_eq!((after_base as u32) ^ ((after_base >> 32) as u32), 0x0000_0040);
    assert_eq!(after_base, expected_ev_pair);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(mut_gen_field.load(Ordering::Acquire), ev_mut_gen);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(load_retained_gp104_mc_gen(uuid_a, boot0), None);
    assert!(
        load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0).unwrap() >= obs_after_ev
    );
    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &mut_gen_field,
            &local_pair,
            &local_mut_gen,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid_a),
            boot0,
            noop_get,
            noop_put,
        ),
        Ok(())
    );
    let rebind_pair = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        Some((nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT, obs_after_ev + 1)),
        noop_put,
    )
    .expect("evidence-required toggle must remain retained on POST-complete rebind");
    assert_eq!(rebind_pair.0, expected_ev_pair);
    assert_eq!((rebind_pair.0 as u32) ^ ((rebind_pair.0 >> 32) as u32), 0x0000_0040);
    assert!(rebind_pair.1);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid_a, boot0, rebind_pair.2, false, noop_put);

    // Edge case: partial retirement of a retained slot (non-evidence PDISP bit 30 plus
    // evidence-required bit 5) must assign a new `pair_gen` and update `claimed_gen` so a
    // subsequent successful restore still clears the slot.
    let part_saved = 0x5c6c_f1e1u32;
    let part_loaded_ev = 0x5c6c_f1c1u32;
    let part_ev_pair = (u64::from(part_loaded_ev) << 32) | u64::from(part_saved);
    let part_loaded_pdisp = 0x1c6c_f1e1u32;
    let part_pdisp_pair = (u64::from(part_loaded_pdisp) << 32) | u64::from(part_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid_a, boot0, noop_get, noop_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        part_ev_pair,
        current_gp104_mc_pair_gen(),
        true,
    ));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid_a),
        boot0,
        part_pdisp_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    let old_slot_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    let part_combined = (u64::from(0x1c6c_f1c1u32) << 32) | u64::from(part_saved);
    baseline.store(part_combined, Ordering::Release);
    claimed_gen.store(old_slot_gen, Ordering::Release);
    mut_gen_field.store(load_retained_gp104_mc_mut_gen(uuid_a, boot0).unwrap(), Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    local_reset_ev_bits.store(0, Ordering::Release);
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        ev_saved,
        ev_loaded,
        true,
    );
    let obs_after_part = current_gp104_mc_pair_gen();
    let _ = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid_a),
        boot0,
        obs_after_part,
        noop_put,
    );
    let new_slot_gen = load_retained_gp104_mc_gen(uuid_a, boot0).unwrap();
    assert_ne!(new_slot_gen, old_slot_gen);
    assert_eq!(claimed_gen.load(Ordering::Acquire), new_slot_gen);
    assert!(
        load_retained_gp104_mc_verified_reset_gen(uuid_a, boot0).unwrap() >= obs_after_part
    );
    assert_eq!(
        (baseline.load(Ordering::Acquire) as u32)
            ^ ((baseline.load(Ordering::Acquire) >> 32) as u32),
        0x0000_0060
    );
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid_a,
        boot0,
        claimed_gen.load(Ordering::Acquire),
        true,
        noop_put,
    );
    assert_eq!(load_retained_gp104_mc_gen(uuid_a, boot0), None);
}

#[test]
fn gp104_unclaimed_empty_slot_records_cold_reset_before_late_handoff() {
    let uuid = [0x32u8; 16];
    let boot0 = 0x1340_00a1u32;
    let test_owner_gen = 0x9002u64;
    fn noop_get() -> bool {
        true
    }
    fn noop_put() {}
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
            clear_retained_gp104_mc_baseline_with_hooks(
                self.0, self.1, pair_gen, true, noop_put,
            );
        }
    }
    let _cleanup = Cleanup(uuid, boot0, test_owner_gen);

    let baseline = AtomicU64::new(0);
    let reset_ev_flag = AtomicBool::new(false);
    let claimed_gen = AtomicU64::new(0);
    let mut_gen_field = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);
    let inconclusive = AtomicBool::new(false);
    let slot_reserved = AtomicBool::new(true);

    // Predecessor's pre-reset posted PDISP (bit 30) toggle that closes late.
    let old_posted_gen = next_gp104_mc_pair_gen();
    let posted_saved = 0x5c6c_f1e1u32;
    let posted_loaded = 0x1c6c_f1e1u32;
    let posted_pair = (u64::from(posted_loaded) << 32) | u64::from(posted_saved);

    // This binding reserves an empty slot (`claimed_gen == 0`) and records only its own
    // evidence-required toggle on bit 6 (`0x40`).
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, noop_get, noop_put));
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);

    let ev_saved = 0x1c6c_f1e1u32;
    let ev_loaded = 0x1c6c_f1a1u32;
    let expected_ev_pair = (u64::from(ev_loaded) << 32) | u64::from(ev_saved);
    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        ev_saved,
        ev_loaded,
        true,
    );
    let obs_gen = current_gp104_mc_pair_gen();
    assert!(old_posted_gen < obs_gen);

    let retired = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_gen,
        noop_put,
    );
    assert_eq!(retired, 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(local_pair.load(Ordering::Acquire), expected_ev_pair);
    assert_eq!(baseline.load(Ordering::Acquire), expected_ev_pair);
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert!(
        load_retained_gp104_mc_verified_reset_gen(uuid, boot0)
            .expect("empty reserved slot must stay retained after cold reset")
            >= obs_gen
    );

    // Late handoff from the removed predecessor arrives after the cold reset; the slot's
    // advanced `verified_reset_gen` must discard the obsolete posted PDISP toggle.
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        posted_pair,
        old_posted_gen,
        false,
    ));
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);

    assert_eq!(
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &baseline,
            &local_dirty,
            &reset_ev_flag,
            &inconclusive,
            &claimed_gen,
            &mut_gen_field,
            &local_pair,
            &local_mut_gen,
            &local_reset_ev_bits,
            &slot_reserved,
            test_owner_gen,
            Some(uuid),
            boot0,
            noop_get,
            noop_put,
        ),
        Ok(())
    );
    let rebind_pair = reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid,
        boot0,
        Some((
            nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT,
            obs_gen + 1,
        )),
        noop_put,
    )
    .expect("only the evidence-required toggle should remain on POST-complete rebind");
    assert_eq!(rebind_pair.0, expected_ev_pair);
    assert_eq!(
        (rebind_pair.0 as u32) ^ ((rebind_pair.0 >> 32) as u32),
        0x0000_0040
    );
    assert!(rebind_pair.1);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, rebind_pair.2, false, noop_put);
}

#[test]
fn gp104_unclaimed_slot_retires_and_releases_without_leaking_to_binding() {
    let uuid = [0x33u8; 16];
    let boot0 = 0x1340_00a1u32;
    let test_owner_gen = 0x9003u64;
    static PINS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn pin_put() {
        let prev = PINS.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "unbalanced GP104 MC module pin put");
    }
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
            clear_retained_gp104_mc_baseline_with_hooks(
                self.0, self.1, pair_gen, true, pin_put,
            );
        }
    }
    let _cleanup = Cleanup(uuid, boot0, test_owner_gen);

    let baseline = AtomicU64::new(0);
    let reset_ev_flag = AtomicBool::new(false);
    let claimed_gen = AtomicU64::new(0);
    let mut_gen_field = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);

    // Case A: unclaimed slot holds an evidence-required toggle on bit 30; cold reset on
    // a binding with `claimed_gen == 0` must not import bit 30 into this binding's baseline.
    let ev_saved = 0x5c6c_f1e1u32;
    let ev_loaded = 0x1c6c_f1e1u32;
    let ev_pair = (u64::from(ev_loaded) << 32) | u64::from(ev_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        ev_pair,
        current_gp104_mc_pair_gen(),
        true,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    let slot_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    assert_eq!(PINS.load(Ordering::Acquire), 1);

    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x5c6c_f1e1,
        0x1c6c_f1e1,
        false,
    );
    let obs_a = current_gp104_mc_pair_gen();
    let retired_a = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_a,
        pin_put,
    );
    assert_eq!(retired_a, 0x4000_0000);
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(mut_gen_field.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), Some(slot_gen));
    assert!(load_retained_gp104_mc_verified_reset_gen(uuid, boot0).unwrap() >= obs_a);
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, slot_gen, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);

    // Case B: unclaimed slot holds only a pre-reset posted toggle with `reserve_refs == 0`;
    // cold reset with `claimed_gen == 0` retires it, releases the empty slot, and unpins.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        ev_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 1);

    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        0x5c6c_f1e1,
        0x1c6c_f1e1,
        false,
    );
    let obs_b = current_gp104_mc_pair_gen();
    let _ = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_b,
        pin_put,
    );
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert_eq!(load_retained_gp104_mc_verified_reset_gen(uuid, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
}

#[test]
fn gp104_imported_only_baseline_retires_slot_on_cold_reset() {
    let uuid = [0x34u8; 16];
    let boot0 = 0x1340_00a1u32;
    let test_owner_gen = 0x9004u64;
    static PINS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn pin_put() {
        let prev = PINS.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "unbalanced GP104 MC module pin put");
    }
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
            clear_retained_gp104_mc_baseline_with_hooks(
                self.0, self.1, pair_gen, true, pin_put,
            );
        }
    }
    let _cleanup = Cleanup(uuid, boot0, test_owner_gen);

    let baseline = AtomicU64::new(0);
    let reset_ev_flag = AtomicBool::new(false);
    let claimed_gen = AtomicU64::new(0);
    let mut_gen_field = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);

    let posted_saved = 0x5c6c_f1e1u32;
    let posted_loaded = 0x1c6c_f1e1u32;
    let posted_pair = (u64::from(posted_loaded) << 32) | u64::from(posted_saved);

    // Case A: imported-only binding with `reserve_refs == 0`; cold reset before reservation
    // must retire the retained slot, clear local imported state, and drop the module pin.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        posted_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    let old_pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    let old_mut_gen = load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap();
    baseline.store(posted_pair, Ordering::Release);
    claimed_gen.store(old_pair_gen, Ordering::Release);
    mut_gen_field.store(old_mut_gen, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);

    let obs_a = current_gp104_mc_pair_gen();
    let retired_a = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_a,
        pin_put,
    );
    assert_eq!(retired_a, 0);
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(mut_gen_field.load(Ordering::Acquire), 0);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert_eq!(load_retained_gp104_mc_verified_reset_gen(uuid, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);

    // Case B: imported-only binding with `reserve_refs == 1`; cold reset clears the pair and
    // imported state while advancing `verified_reset_gen` on the reserved empty slot.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        posted_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    let pair_gen_b = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    let mut_gen_b = load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap();
    baseline.store(posted_pair, Ordering::Release);
    claimed_gen.store(pair_gen_b, Ordering::Release);
    mut_gen_field.store(mut_gen_b, Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);

    let obs_b = current_gp104_mc_pair_gen();
    let retired_b = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_b,
        pin_put,
    );
    assert_eq!(retired_b, 0);
    assert_eq!(baseline.load(Ordering::Acquire), 0);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(mut_gen_field.load(Ordering::Acquire), 0);
    assert!(!reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert!(
        load_retained_gp104_mc_verified_reset_gen(uuid, boot0)
            .expect("reserved empty slot must record verified_reset_gen")
            >= obs_b
    );
    assert_eq!(PINS.load(Ordering::Acquire), 1);
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);

    // Case C: imported-only binding with both posted bit 30 and evidence-required bit 5;
    // partial retirement updates `claimed_gen`, `verified_reset_gen`, and `baseline`.
    let ev_loaded = 0x5c6c_f1c1u32;
    let ev_pair = (u64::from(ev_loaded) << 32) | u64::from(posted_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        ev_pair,
        current_gp104_mc_pair_gen(),
        true,
    ));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        posted_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    let old_gen_c = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    let combined_c = (u64::from(0x1c6c_f1c1u32) << 32) | u64::from(posted_saved);
    baseline.store(combined_c, Ordering::Release);
    claimed_gen.store(old_gen_c, Ordering::Release);
    mut_gen_field.store(load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap(), Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);

    let obs_c = current_gp104_mc_pair_gen();
    let _ = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_c,
        pin_put,
    );
    let new_gen_c = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    assert_ne!(new_gen_c, old_gen_c);
    assert_eq!(claimed_gen.load(Ordering::Acquire), new_gen_c);
    assert!(load_retained_gp104_mc_verified_reset_gen(uuid, boot0).unwrap() >= obs_c);
    let after_c = baseline.load(Ordering::Acquire);
    assert_eq!((after_c as u32) ^ ((after_c >> 32) as u32), 0x0000_0020);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, new_gen_c, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
}

#[test]
fn gp104_cold_reset_rebuilds_baseline_saved_bit_for_local_only_toggle() {
    let uuid = [0x35u8; 16];
    let boot0 = 0x1340_00a1u32;
    let test_owner_gen = 0x9005u64;
    static PINS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn pin_put() {
        let prev = PINS.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "unbalanced GP104 MC module pin put");
    }
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
            clear_retained_gp104_mc_baseline_with_hooks(
                self.0, self.1, pair_gen, true, pin_put,
            );
        }
    }
    let _cleanup = Cleanup(uuid, boot0, test_owner_gen);

    let baseline = AtomicU64::new(0);
    let reset_ev_flag = AtomicBool::new(false);
    let claimed_gen = AtomicU64::new(0);
    let mut_gen_field = AtomicU64::new(0);
    let local_dirty = AtomicBool::new(false);
    let local_pair = AtomicU64::new(0);
    let local_mut_gen = AtomicU64::new(0);
    let local_reset_ev_bits = AtomicU32::new(0);

    // Imported non-evidence 1 -> 0 toggle on PDISP bit 30, plus evidence-required local
    // 0 -> 1 toggle on bit 30. On cold reset, `base_retire_mask` is 0 while bit 30 survives
    // only locally, so `baseline` must rebuild bit 30 from `local_pair` (saved=0, loaded=1).
    let imp_saved = 0x5c6c_f1e1u32;
    let imp_loaded = 0x1c6c_f1e1u32;
    let imp_pair = (u64::from(imp_loaded) << 32) | u64::from(imp_saved);
    let loc_saved = 0x1c6c_f1e1u32;
    let loc_loaded = 0x5c6c_f1e1u32;
    let loc_pair = (u64::from(loc_loaded) << 32) | u64::from(loc_saved);

    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        imp_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    let imp_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    baseline.store(imp_pair, Ordering::Release);
    claimed_gen.store(imp_gen, Ordering::Release);
    mut_gen_field.store(load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap(), Ordering::Release);
    reset_ev_flag.store(false, Ordering::Release);

    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        loc_saved,
        loc_loaded,
        true,
    );
    let loc_gen = local_mut_gen.load(Ordering::Acquire);
    let obs_a = current_gp104_mc_pair_gen();
    let retired_a = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_a,
        pin_put,
    );
    assert_eq!(retired_a, 0);
    assert_eq!(local_pair.load(Ordering::Acquire), loc_pair);
    let after_a = baseline.load(Ordering::Acquire);
    assert_eq!(after_a, loc_pair);
    assert_eq!(after_a as u32 & (1 << 30), 0);
    assert_ne!((after_a >> 32) as u32 & (1 << 30), 0);
    assert!(reset_ev_flag.load(Ordering::Acquire));
    assert_eq!(mut_gen_field.load(Ordering::Acquire), loc_gen);
    assert_eq!(claimed_gen.load(Ordering::Acquire), 0);
    assert_eq!(load_retained_gp104_mc_gen(uuid, boot0), None);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    clear_local_gp104_mc_bit_gens(test_owner_gen);

    // Same setup, plus a protected imported toggle on bit 5 (saved=1, loaded=0):
    // bit 30 must rebuild from `local_pair` (saved=0, loaded=1) while bit 5 keeps its
    // imported saved value (saved=1, loaded=0).
    let ev_bit5_loaded = 0x5c6c_f1c1u32;
    let ev_bit5_pair = (u64::from(ev_bit5_loaded) << 32) | u64::from(imp_saved);
    let combined_b = (u64::from(0x1c6c_f1c1u32) << 32) | u64::from(imp_saved);
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        ev_bit5_pair,
        current_gp104_mc_pair_gen(),
        true,
    ));
    assert!(retain_gp104_mc_baseline_for_identity(
        Some(uuid),
        boot0,
        imp_pair,
        current_gp104_mc_pair_gen(),
        false,
    ));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    let old_gen_b = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    baseline.store(combined_b, Ordering::Release);
    claimed_gen.store(old_gen_b, Ordering::Release);
    mut_gen_field.store(load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap(), Ordering::Release);
    reset_ev_flag.store(true, Ordering::Release);
    local_dirty.store(false, Ordering::Release);
    local_pair.store(0, Ordering::Release);
    local_mut_gen.store(0, Ordering::Release);
    local_reset_ev_bits.store(0, Ordering::Release);

    record_gp104_mc_baseline_fields(
        &baseline,
        &reset_ev_flag,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        loc_saved,
        loc_loaded,
        true,
    );
    let obs_b = current_gp104_mc_pair_gen();
    let retired_b = retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        &baseline,
        &reset_ev_flag,
        &claimed_gen,
        &mut_gen_field,
        &local_dirty,
        &local_pair,
        &local_mut_gen,
        &local_reset_ev_bits,
        test_owner_gen,
        Some(uuid),
        boot0,
        obs_b,
        pin_put,
    );
    assert_eq!(retired_b, 0);
    let after_b = baseline.load(Ordering::Acquire);
    let after_saved = after_b as u32;
    let after_loaded = (after_b >> 32) as u32;
    assert_eq!(after_saved & (1 << 30), 0, "PDISP saved bit must match local_pair");
    assert_ne!(after_loaded & (1 << 30), 0, "PDISP loaded bit must match local_pair");
    assert_ne!(after_saved & 0x20, 0, "protected imported bit 5 saved must remain 1");
    assert_eq!(after_loaded & 0x20, 0, "protected imported bit 5 loaded must remain 0");
    assert!(reset_ev_flag.load(Ordering::Acquire));
    let new_gen_b = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    assert_ne!(new_gen_b, old_gen_b);
    assert_eq!(claimed_gen.load(Ordering::Acquire), new_gen_b);
    clear_local_gp104_mc_bit_gens(test_owner_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, new_gen_b, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
}

#[test]
fn gp104_mc_merge_keeps_earliest_saved_bit_in_either_handoff_order() {
    let uuid = [0x44u8; 16];
    let boot0 = 0x1340_00a1u32;
    static PINS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn pin_put() {
        let prev = PINS.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0, "unbalanced GP104 MC module pin put");
    }
    struct Cleanup([u8; 16], u32, u64, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            clear_local_gp104_mc_bit_gens(self.3);
            for _ in 0..4 {
                let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
                clear_retained_gp104_mc_baseline_with_hooks(
                    self.0, self.1, pair_gen, true, pin_put,
                );
            }
        }
    }
    let pred_owner = 0x9101u64;
    let succ_owner = 0x9102u64;
    let _cleanup = Cleanup(uuid, boot0, pred_owner, succ_owner);

    // Predecessor (earlier) saw PDISP bit 30 = 0 and left it = 1; successor (later) saw
    // PDISP bit 30 = 1 and cleared it to 0.
    let pred_saved = 0x0000_7121u32;
    let pred_loaded = 0x5c6c_f1e1u32;
    let succ_saved = 0x5c6c_f1e1u32;
    let succ_loaded = 0x1c6c_f1e1u32;
    let expected_pair = (u64::from(pred_loaded) << 32) | u64::from(pred_saved);

    let record_owner = |owner_gen: u64, saved: u32, loaded: u32| {
        let baseline = AtomicU64::new(0);
        let reset_ev_flag = AtomicBool::new(false);
        let mut_gen_field = AtomicU64::new(0);
        let local_dirty = AtomicBool::new(false);
        let local_pair = AtomicU64::new(0);
        let local_mut_gen = AtomicU64::new(0);
        let local_reset_ev_bits = AtomicU32::new(0);
        record_gp104_mc_baseline_fields(
            &baseline,
            &reset_ev_flag,
            &mut_gen_field,
            &local_dirty,
            &local_pair,
            &local_mut_gen,
            &local_reset_ev_bits,
            owner_gen,
            saved,
            loaded,
            false,
        );
        (
            baseline,
            reset_ev_flag,
            mut_gen_field,
            local_dirty,
            local_pair,
            local_mut_gen,
            local_reset_ev_bits,
        )
    };
    let handoff_owner = |owner_gen: u64,
                         state: &(
        AtomicU64,
        AtomicBool,
        AtomicU64,
        AtomicBool,
        AtomicU64,
        AtomicU64,
        AtomicU32,
    )| {
        let inconclusive = AtomicBool::new(false);
        let claimed_gen = AtomicU64::new(0);
        let slot_reserved = AtomicBool::new(true);
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &state.0,
            &state.3,
            &state.1,
            &inconclusive,
            &claimed_gen,
            &state.2,
            &state.4,
            &state.5,
            &state.6,
            &slot_reserved,
            owner_gen,
            Some(uuid),
            boot0,
            pin_get,
            pin_put,
        )
        .unwrap();
    };

    let mut results = [0u64; 2];
    for (idx, succ_first) in [false, true].into_iter().enumerate() {
        assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
        assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
        let pred = record_owner(pred_owner, pred_saved, pred_loaded);
        let pred_gen = pred.5.load(Ordering::Acquire);
        let succ = record_owner(succ_owner, succ_saved, succ_loaded);
        let succ_gen = succ.5.load(Ordering::Acquire);
        assert!(pred_gen < succ_gen);

        if succ_first {
            handoff_owner(succ_owner, &succ);
            handoff_owner(pred_owner, &pred);
        } else {
            handoff_owner(pred_owner, &pred);
            handoff_owner(succ_owner, &succ);
        }

        let merged = load_retained_gp104_mc_baseline(uuid, boot0).unwrap();
        let (bit_mut, bit_saved) = load_retained_gp104_mc_bit_gens(uuid, boot0).unwrap();
        assert_eq!(merged, expected_pair, "succ_first={succ_first}");
        assert_eq!(merged as u32 & (1 << 30), 0, "PDISP saved bit must stay 0");
        assert_eq!(bit_saved[30], pred_gen, "succ_first={succ_first}");
        assert_eq!(bit_mut[30], succ_gen, "succ_first={succ_first}");
        assert_eq!(
            load_retained_gp104_mc_mut_gen(uuid, boot0),
            Some(succ_gen),
            "succ_first={succ_first}"
        );
        results[idx] = merged;

        let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
        clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
        assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), None);
        assert_eq!(PINS.load(Ordering::Acquire), 0);
    }
    assert_eq!(results[0], results[1]);

    // Cold reset superseding pred_gen (but not succ_gen) discards pred before comparing
    // saved_gen, so successor's PDISP=1 saved bit wins.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    let pred = record_owner(pred_owner, pred_saved, pred_loaded);
    let pred_gen = pred.5.load(Ordering::Acquire);
    let obs_between = current_gp104_mc_pair_gen();
    assert!(obs_between >= pred_gen);
    let succ = record_owner(succ_owner, succ_saved, succ_loaded);
    let succ_gen = succ.5.load(Ordering::Acquire);
    assert!(succ_gen > obs_between);
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid,
            boot0,
            Some((0, obs_between)),
            pin_put,
        ),
        None
    );
    handoff_owner(succ_owner, &succ);
    handoff_owner(pred_owner, &pred);
    let after_reset_pair = (u64::from(succ_loaded) << 32) | u64::from(succ_saved);
    assert_eq!(
        load_retained_gp104_mc_baseline(uuid, boot0),
        Some(after_reset_pair)
    );
    let (bit_mut, bit_saved) = load_retained_gp104_mc_bit_gens(uuid, boot0).unwrap();
    assert_eq!(bit_saved[30], succ_gen);
    assert_eq!(bit_mut[30], succ_gen);
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);

    // Single owner toggling bit 30 twice keeps earliest saved_gen and newest mut_gen.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    let pred = record_owner(pred_owner, pred_saved, pred_loaded);
    let first_gen = pred.5.load(Ordering::Acquire);
    record_gp104_mc_baseline_fields(
        &pred.0,
        &pred.1,
        &pred.2,
        &pred.3,
        &pred.4,
        &pred.5,
        &pred.6,
        pred_owner,
        succ_saved,
        succ_loaded,
        false,
    );
    let second_gen = pred.5.load(Ordering::Acquire);
    assert!(second_gen > first_gen);
    let succ = record_owner(succ_owner, succ_saved, succ_loaded);
    let third_gen = succ.5.load(Ordering::Acquire);
    assert!(third_gen > second_gen);
    handoff_owner(succ_owner, &succ);
    handoff_owner(pred_owner, &pred);
    assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), Some(expected_pair));
    let (bit_mut, bit_saved) = load_retained_gp104_mc_bit_gens(uuid, boot0).unwrap();
    assert_eq!(bit_saved[30], first_gen);
    assert_eq!(bit_mut[30], third_gen);
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);

    // Equal saved_gen tie-breaks deterministically by keeping the existing saved bit.
    assert!(reserve_gp104_mc_slot_with_hooks(uuid, boot0, pin_get, pin_put));
    let eq_gen = next_gp104_mc_pair_gen();
    let pair_a = (u64::from(pred_loaded) << 32) | u64::from(pred_saved);
    let pair_b = (u64::from(succ_loaded) << 32) | u64::from(succ_saved);
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid), boot0, pair_a, eq_gen, false));
    assert!(retain_gp104_mc_baseline_for_identity(Some(uuid), boot0, pair_b, eq_gen, false));
    assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), Some(pair_a));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
}

#[test]
fn gp104_mc_baseline_pins_only_on_unrestored_handoff_or_failed_restore() {
    static TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static PINS: AtomicU32 = AtomicU32::new(0);
    static GETS: AtomicU32 = AtomicU32::new(0);
    static PUTS: AtomicU32 = AtomicU32::new(0);
    fn pin_get() -> bool {
        GETS.fetch_add(1, Ordering::AcqRel);
        PINS.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn fail_get() -> bool {
        GETS.fetch_add(1, Ordering::AcqRel);
        false
    }
    fn pin_put() {
        PUTS.fetch_add(1, Ordering::AcqRel);
        PINS.fetch_sub(1, Ordering::AcqRel);
    }
    fn reset_counters() {
        PINS.store(0, Ordering::Release);
        GETS.store(0, Ordering::Release);
        PUTS.store(0, Ordering::Release);
    }
    struct LocalState {
        baseline: AtomicU64,
        reset_ev: AtomicBool,
        inconclusive: AtomicBool,
        claimed_gen: AtomicU64,
        mut_gen: AtomicU64,
        local_dirty: AtomicBool,
        local_pair: AtomicU64,
        local_mut_gen: AtomicU64,
        local_reset_ev_bits: AtomicU32,
        slot_reserved: AtomicBool,
    }
    impl LocalState {
        fn new() -> Self {
            Self {
                baseline: AtomicU64::new(0),
                reset_ev: AtomicBool::new(false),
                inconclusive: AtomicBool::new(false),
                claimed_gen: AtomicU64::new(0),
                mut_gen: AtomicU64::new(0),
                local_dirty: AtomicBool::new(false),
                local_pair: AtomicU64::new(0),
                local_mut_gen: AtomicU64::new(0),
                local_reset_ev_bits: AtomicU32::new(0),
                slot_reserved: AtomicBool::new(true),
            }
        }
    }
    let _lock = TABLE.lock().unwrap_or_else(|e| e.into_inner());
    let uuid = [0x8au8; 16];
    let boot0 = 0x1340_00a1;
    let owner_gen = 99_401u64;
    let (saved_pmc, loaded_pmc) = (0x7121u32, 0x1c6c_f1e1u32);
    let pair = (u64::from(loaded_pmc) << 32) | u64::from(saved_pmc);
    let record_dirty = |st: &LocalState| {
        record_gp104_mc_baseline_fields(
            &st.baseline,
            &st.reset_ev,
            &st.mut_gen,
            &st.local_dirty,
            &st.local_pair,
            &st.local_mut_gen,
            &st.local_reset_ev_bits,
            owner_gen,
            saved_pmc,
            loaded_pmc,
            false,
        );
    };
    let handoff = |st: &LocalState, get: fn() -> bool| {
        handoff_gp104_mc_baseline_on_close_with_hooks(
            &st.baseline,
            &st.local_dirty,
            &st.reset_ev,
            &st.inconclusive,
            &st.claimed_gen,
            &st.mut_gen,
            &st.local_pair,
            &st.local_mut_gen,
            &st.local_reset_ev_bits,
            &st.slot_reserved,
            owner_gen,
            Some(uuid),
            boot0,
            get,
            pin_put,
        )
    };
    struct Cleanup([u8; 16], u32, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            clear_local_gp104_mc_bit_gens(self.2);
            for _ in 0..4 {
                let pair_gen = load_retained_gp104_mc_gen(self.0, self.1).unwrap_or(0);
                clear_retained_gp104_mc_baseline_with_hooks(
                    self.0, self.1, pair_gen, true, pin_put,
                );
            }
        }
    }
    // Ensure no leftover slot from any prior interrupted run.
    let _cleanup = Cleanup(uuid, boot0, owner_gen);
    clear_local_gp104_mc_bit_gens(owner_gen);
    for _ in 0..4 {
        let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap_or(0);
        clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, true, pin_put);
    }
    reset_counters();

    // 1. Live runtime with recorded changed pair keeps pin count at 0; clean restore skips module_put.
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    let st = LocalState::new();
    record_dirty(&st);
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| (s.occupied, s.module_pinned, s.reserve_refs)), Some((true, false, 1)));
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    assert_eq!(GETS.load(Ordering::Acquire), 0);
    assert_eq!(PUTS.load(Ordering::Acquire), 0);
    clear_local_gp104_mc_bit_gens(owner_gen);
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, 0, true, pin_put);
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.occupied), None);
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0, 0));

    // 2. Failed/skipped restore pins the slot to 1; handoff does not double-pin; later clear puts once.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    let st = LocalState::new();
    record_dirty(&st);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    assert!(pin_gp104_mc_slot_with_hooks(uuid, boot0, false, pin_get, pin_put));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire)), (1, 1));
    assert_eq!(handoff(&st, pin_get), Ok(()));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (1, 1, 0));
    assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), Some(pair));
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 1));

    // 3. Direct close handoff from an unpinned runtime pins to 1 and unpins once on clear.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    let st = LocalState::new();
    record_dirty(&st);
    assert_eq!(PINS.load(Ordering::Acquire), 0);
    assert_eq!(handoff(&st, pin_get), Ok(()));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (1, 1, 0));
    assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), Some(pair));
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 1));

    // 4. Module exit (module_get returns false) must not fail close_resources or leak puts.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    let st = LocalState::new();
    record_dirty(&st);
    assert!(!pin_gp104_mc_slot_with_hooks(uuid, boot0, false, fail_get, pin_put));
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.module_pinned), Some(false));
    assert_eq!(handoff(&st, fail_get), Ok(()));
    assert_eq!(st.baseline.load(Ordering::Acquire), 0);
    assert!(!st.local_dirty.load(Ordering::Acquire));
    assert_eq!(load_retained_gp104_mc_baseline(uuid, boot0), Some(pair));
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.module_pinned), Some(false));
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0));
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap();
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, pair_gen, false, pin_put);
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0));

    // 5. Cold-reset-superseded handoff leaves slot empty and never calls module_get.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    let st = LocalState::new();
    record_dirty(&st);
    let obs_after = current_gp104_mc_pair_gen();
    assert_eq!(
        reconcile_retained_gp104_mc_baseline_with_hooks(
            uuid,
            boot0,
            Some((0, obs_after)),
            pin_put,
        ),
        None
    );
    assert_eq!(handoff(&st, pin_get), Ok(()));
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.occupied), None);
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0, 0));

    // 6. require_pair skips pinning an empty reserved slot without calling module_get.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    assert!(!pin_gp104_mc_slot_with_hooks(uuid, boot0, true, pin_get, pin_put));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire)), (0, 0));
    release_unused_gp104_mc_slot_with_hooks(uuid, boot0, pin_put);
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0));

    // 7. Clean restore on a previously pinned slot with reserve_refs == 1 puts exactly once.
    reset_counters();
    assert!(reserve_gp104_mc_slot_unpinned(uuid, boot0));
    assert!(pin_gp104_mc_slot_with_hooks(uuid, boot0, false, pin_get, pin_put));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire)), (1, 1));
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, 0, true, pin_put);
    assert_eq!(load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.occupied), None);
    assert_eq!((PINS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 1));

    // 8. Handoff when retain fails (no slot) still returns Err(-5) and preserves local state.
    reset_counters();
    let st = LocalState::new();
    st.slot_reserved.store(false, Ordering::Release);
    record_dirty(&st);
    assert_eq!(handoff(&st, pin_get), Err(-5));
    assert_eq!(st.baseline.load(Ordering::Acquire), pair);
    assert!(st.local_dirty.load(Ordering::Acquire));
    assert_eq!((PINS.load(Ordering::Acquire), GETS.load(Ordering::Acquire), PUTS.load(Ordering::Acquire)), (0, 0, 0));
    clear_local_gp104_mc_bit_gens(owner_gen);
}
