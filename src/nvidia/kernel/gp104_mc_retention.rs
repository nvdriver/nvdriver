fn merge_gp104_mc_pair(cur: u64, saved_pmc: u32, loaded_pmc: u32) -> u64 {
    merge_gp104_mc_pair_with_saved_gens(cur, saved_pmc, loaded_pmc, 0)
}

fn merge_gp104_mc_pair_with_saved_gens(
    cur: u64,
    saved_pmc: u32,
    loaded_pmc: u32,
    earlier_overlap: u32,
) -> u64 {
    if cur == 0 {
        return if saved_pmc == loaded_pmc {
            0
        } else {
            (u64::from(loaded_pmc) << 32) | u64::from(saved_pmc)
        };
    }
    let prev_saved = cur as u32;
    let prev_loaded = (cur >> 32) as u32;
    let prev_toggled = prev_loaded ^ prev_saved;
    let in_toggled = loaded_pmc ^ saved_pmc;
    // Preserve the value observed before the earliest unrestored toggle for each bit,
    // whether newly tracked (`new_only`) or an earlier-generation handoff arriving after
    // a newer owner (`earlier_overlap`).
    let new_only = in_toggled & !prev_toggled;
    let replace_mask = new_only | (earlier_overlap & in_toggled & prev_toggled);
    let eff_saved = (prev_saved & !replace_mask) | (saved_pmc & replace_mask);
    let eff_loaded = eff_saved ^ (prev_toggled | new_only);
    if eff_saved == eff_loaded {
        0
    } else {
        (u64::from(eff_loaded) << 32) | u64::from(eff_saved)
    }
}

struct RetainedGp104McBaseline {
    occupied: bool,
    module_pinned: bool,
    reset_evidence_required: bool,
    reserve_refs: u32,
    pair_gen: u64,
    mut_gen: u64,
    // Highest `NEXT_GP104_MC_PAIR_GEN - 1` snapshot at which a verified cold reset was
    // observed for this die while the slot was occupied, preventing a late pre-reset handoff
    // from merging obsolete toggles into an empty or post-reset pair.
    verified_reset_gen: u64,
    // Per-bit mutation generation (newest, for reset retirement), earliest unrestored saved
    // generation (for order-independent saved-bit merge), and reset-evidence mask so a newer
    // post-reset mutation merged in the same slot cannot shield older pre-reset toggle bits
    // from retirement or overwrite an earlier owner's saved bit.
    reset_ev_bits: u32,
    bit_mut_gen: [u64; 32],
    bit_saved_gen: [u64; 32],
    silicon_uuid: [u8; 16],
    boot0: u32,
    pair: u64,
}

const EMPTY_RETAINED_GP104_MC: RetainedGp104McBaseline = RetainedGp104McBaseline {
    occupied: false,
    module_pinned: false,
    reset_evidence_required: false,
    reserve_refs: 0,
    pair_gen: 0,
    mut_gen: 0,
    verified_reset_gen: 0,
    reset_ev_bits: 0,
    bit_mut_gen: [0u64; 32],
    bit_saved_gen: [0u64; 32],
    silicon_uuid: [0u8; 16],
    boot0: 0,
    pair: 0,
};

static NEXT_GP104_MC_PAIR_GEN: AtomicU64 = AtomicU64::new(1);

fn next_gp104_mc_pair_gen() -> u64 {
    loop {
        let generation = NEXT_GP104_MC_PAIR_GEN.fetch_add(1, Ordering::AcqRel);
        if generation != 0 {
            return generation;
        }
    }
}

fn current_gp104_mc_pair_gen() -> u64 {
    NEXT_GP104_MC_PAIR_GEN.load(Ordering::Acquire).saturating_sub(1)
}

fn zero_gp104_mc_bit_mut_gen(arr: &mut [u64; 32]) {
    let mut i = 0usize;
    while i < 32 {
        // SAFETY: `arr` is an exclusively borrowed `[u64; 32]` and `i < 32`; volatile write
        // prevents LLVM from lowering the zero loop to a `memset` call in the kernel object.
        unsafe { core::ptr::write_volatile(&mut arr[i], 0) };
        i += 1;
    }
}

#[derive(Clone, Copy)]
struct LocalGp104McBitGenEntry {
    owner_gen: u64,
    bit_mut_gen: [u64; 32],
    bit_saved_gen: [u64; 32],
}

const EMPTY_LOCAL_GP104_MC_BIT_GEN_ENTRY: LocalGp104McBitGenEntry = LocalGp104McBitGenEntry {
    owner_gen: 0,
    bit_mut_gen: [0u64; 32],
    bit_saved_gen: [0u64; 32],
};

struct LocalGp104McBitGenTable(UnsafeCell<[LocalGp104McBitGenEntry; 32]>);
// SAFETY: every access to `LOCAL_GP104_MC_BIT_GENS` is serialized by `ClockRetentionGuard`.
unsafe impl Sync for LocalGp104McBitGenTable {}

static LOCAL_GP104_MC_BIT_GENS: LocalGp104McBitGenTable =
    LocalGp104McBitGenTable(UnsafeCell::new([EMPTY_LOCAL_GP104_MC_BIT_GEN_ENTRY; 32]));

fn record_local_gp104_mc_bit_gens(
    owner_gen: u64,
    merged_toggle: u32,
    incoming_toggle: u32,
    mut_gen: u64,
) {
    if owner_gen == 0 {
        return;
    }
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `LOCAL_GP104_MC_BIT_GENS`.
    let entries = unsafe { &mut *LOCAL_GP104_MC_BIT_GENS.0.get() };
    let slot = if let Some(existing) = entries.iter_mut().find(|e| e.owner_gen == owner_gen) {
        existing
    } else if let Some(free) = entries.iter_mut().find(|e| e.owner_gen == 0) {
        free.owner_gen = owner_gen;
        zero_gp104_mc_bit_mut_gen(&mut free.bit_mut_gen);
        zero_gp104_mc_bit_mut_gen(&mut free.bit_saved_gen);
        free
    } else {
        return;
    };
    let mut b = 0usize;
    while b < 32 {
        let bit = 1u32 << b;
        if (merged_toggle & bit) == 0 {
            slot.bit_mut_gen[b] = 0;
            slot.bit_saved_gen[b] = 0;
        } else if (incoming_toggle & bit) != 0 {
            slot.bit_mut_gen[b] = slot.bit_mut_gen[b].max(mut_gen);
            if slot.bit_saved_gen[b] == 0 || mut_gen < slot.bit_saved_gen[b] {
                slot.bit_saved_gen[b] = mut_gen;
            }
        }
        b += 1;
    }
}

#[cfg(test)]
fn load_local_gp104_mc_bit_gens(owner_gen: u64, out: *mut [u64; 32]) -> bool {
    if owner_gen == 0 {
        return false;
    }
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `LOCAL_GP104_MC_BIT_GENS`.
    let entries = unsafe { &*LOCAL_GP104_MC_BIT_GENS.0.get() };
    let Some(entry) = entries.iter().find(|e| e.owner_gen == owner_gen) else {
        return false;
    };
    let mut b = 0usize;
    while b < 32 {
        // SAFETY: caller provides a valid writable `*mut [u64; 32]` and `b < 32`; volatile
        // write prevents LLVM from lowering the copy loop to `memcpy` in the kernel object.
        unsafe { core::ptr::write_volatile(&mut (*out)[b], entry.bit_mut_gen[b]) };
        b += 1;
    }
    true
}

fn clear_local_gp104_mc_bit_gens(owner_gen: u64) {
    if owner_gen == 0 {
        return;
    }
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `LOCAL_GP104_MC_BIT_GENS`.
    let entries = unsafe { &mut *LOCAL_GP104_MC_BIT_GENS.0.get() };
    if let Some(entry) = entries.iter_mut().find(|e| e.owner_gen == owner_gen) {
        entry.owner_gen = 0;
        zero_gp104_mc_bit_mut_gen(&mut entry.bit_mut_gen);
        zero_gp104_mc_bit_mut_gen(&mut entry.bit_saved_gen);
    }
}

fn reset_gp104_mc_slot(slot: &mut RetainedGp104McBaseline) {
    slot.occupied = false;
    slot.module_pinned = false;
    slot.reset_evidence_required = false;
    slot.reserve_refs = 0;
    slot.pair_gen = 0;
    slot.mut_gen = 0;
    slot.verified_reset_gen = 0;
    slot.reset_ev_bits = 0;
    zero_gp104_mc_bit_mut_gen(&mut slot.bit_mut_gen);
    zero_gp104_mc_bit_mut_gen(&mut slot.bit_saved_gen);
    nv_rs_core::le::idx::zero(&mut slot.silicon_uuid);
    slot.boot0 = 0;
    slot.pair = 0;
}

/// Whether `slot` is the occupied GP104 MC retention slot for `(uuid, boot0)`.
fn gp104_mc_slot_matches(slot: &RetainedGp104McBaseline, uuid: &[u8; 16], boot0: u32) -> bool {
    slot.occupied && slot.boot0 == boot0 && nv_rs_core::le::idx::eq(&slot.silicon_uuid, uuid)
}

struct RetainedGp104McTable(UnsafeCell<[RetainedGp104McBaseline; 32]>);
// SAFETY: every access to `RETAINED_GP104_MC_BASELINES` is serialized by `ClockRetentionGuard`.
unsafe impl Sync for RetainedGp104McTable {}

static RETAINED_GP104_MC_BASELINES: RetainedGp104McTable =
    RetainedGp104McTable(UnsafeCell::new([EMPTY_RETAINED_GP104_MC; 32]));
static HAS_RETAINED_GP104_MC: AtomicBool = AtomicBool::new(false);

fn has_any_retained_gp104_mc_baseline() -> bool {
    HAS_RETAINED_GP104_MC.load(Ordering::Acquire)
}

/// Reserves retention-table capacity for `(uuid, boot0)` without taking a module reference.
/// The reference is taken lazily by `pin_gp104_mc_slot_with_hooks` only when an unrestored
/// pair must outlive the runtime worker.
fn reserve_gp104_mc_slot_unpinned(uuid: [u8; 16], boot0: u32) -> bool {
    if nv_rs_core::le::idx::eq(&uuid, &[0u8; 16]) {
        return false;
    }
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
    let slots = unsafe { &mut *RETAINED_GP104_MC_BASELINES.0.get() };
    if let Some(slot) = slots
        .iter_mut()
        .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
    {
        let Some(next) = slot.reserve_refs.checked_add(1) else {
            return false;
        };
        slot.reserve_refs = next;
        return true;
    }
    let Some(slot) = slots.iter_mut().find(|s| !s.occupied) else {
        return false;
    };
    reset_gp104_mc_slot(slot);
    slot.occupied = true;
    slot.module_pinned = false;
    slot.reserve_refs = 1;
    nv_rs_core::le::idx::copy(&mut slot.silicon_uuid, &uuid);
    slot.boot0 = boot0;
    HAS_RETAINED_GP104_MC.store(true, Ordering::Release);
    true
}

/// Acquires a single module reference for the occupied GP104 retention slot matching
/// `(uuid, boot0)` if it is not already pinned. When `require_pair` is `true`, skips
/// pinning if no unrestored pair remains in the slot. Returns `false` if no eligible slot
/// exists or if `module_get` refuses (for example during module exit).
fn pin_gp104_mc_slot_with_hooks(
    uuid: [u8; 16],
    boot0: u32,
    require_pair: bool,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    if nv_rs_core::le::idx::eq(&uuid, &[0u8; 16]) {
        return false;
    }
    {
        let _guard = ClockRetentionGuard::lock();
        // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
        let slots = unsafe { &*RETAINED_GP104_MC_BASELINES.0.get() };
        let Some(slot) = slots
            .iter()
            .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
        else {
            return false;
        };
        if require_pair && slot.pair == 0 {
            return false;
        }
        if slot.module_pinned {
            return true;
        }
    }
    if !module_get() {
        return false;
    }
    let (ok, need_put) = {
        let _guard = ClockRetentionGuard::lock();
        // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
        let slots = unsafe { &mut *RETAINED_GP104_MC_BASELINES.0.get() };
        if let Some(slot) = slots
            .iter_mut()
            .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
        {
            if require_pair && slot.pair == 0 {
                (false, true)
            } else if slot.module_pinned {
                (true, true)
            } else {
                slot.module_pinned = true;
                (true, false)
            }
        } else {
            (false, true)
        }
    };
    if need_put {
        module_put();
    }
    ok
}

#[cfg(test)]
fn reserve_gp104_mc_slot_with_hooks(
    uuid: [u8; 16],
    boot0: u32,
    module_get: fn() -> bool,
    module_put: fn(),
) -> bool {
    if !reserve_gp104_mc_slot_unpinned(uuid, boot0) {
        return false;
    }
    if !pin_gp104_mc_slot_with_hooks(uuid, boot0, false, module_get, module_put) {
        release_unused_gp104_mc_slot_with_hooks(uuid, boot0, module_put);
        return false;
    }
    true
}

fn release_unused_gp104_mc_slot_with_hooks(uuid: [u8; 16], boot0: u32, module_put: fn()) {
    clear_retained_gp104_mc_baseline_with_hooks(uuid, boot0, 0, true, module_put);
}

fn retain_gp104_mc_baseline_for_identity(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    pair: u64,
    mut_gen: u64,
    reset_evidence_required: bool,
) -> bool {
    let toggle = (pair as u32) ^ ((pair >> 32) as u32);
    let reset_ev_bits = if reset_evidence_required { toggle } else { 0 };
    retain_gp104_mc_baseline_with_bits_for_identity(
        silicon_uuid,
        boot0,
        pair,
        0,
        mut_gen,
        reset_ev_bits,
    )
}

fn retain_gp104_mc_baseline_with_bits_for_identity(
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    pair: u64,
    local_owner_gen: u64,
    fallback_mut_gen: u64,
    reset_ev_bits: u32,
) -> bool {
    let (saved_pmc, loaded_pmc) = (pair as u32, (pair >> 32) as u32);
    let incoming_toggle = saved_pmc ^ loaded_pmc;
    if pair == 0 || incoming_toggle == 0 {
        return true;
    }
    let Some(uuid) = silicon_uuid.filter(|u| !nv_rs_core::le::idx::eq(u, &[0u8; 16])) else {
        return false;
    };
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to both disjoint static tables.
    let (slots, local_entries) = unsafe {
        (
            &mut *RETAINED_GP104_MC_BASELINES.0.get(),
            &*LOCAL_GP104_MC_BIT_GENS.0.get(),
        )
    };
    let Some(slot) = slots
        .iter_mut()
        .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
    else {
        return false;
    };
    let local_entry = (local_owner_gen != 0)
        .then(|| local_entries.iter().find(|e| e.owner_gen == local_owner_gen))
        .flatten();
    let bit_mut_of = |b: usize| -> u64 {
        match local_entry {
            Some(entry) => entry.bit_mut_gen[b],
            None => fallback_mut_gen,
        }
    };
    let bit_saved_of = |b: usize| -> u64 {
        match local_entry {
            Some(entry) => entry.bit_saved_gen[b],
            None => fallback_mut_gen,
        }
    };
    let mut active_mask = 0u32;
    let mut b = 0usize;
    while b < 32 {
        let bit = 1u32 << b;
        if (incoming_toggle & bit) != 0 {
            let bit_gen = bit_mut_of(b);
            let bit_reset_ev = (reset_ev_bits & bit) != 0;
            let superseded = !bit_reset_ev
                && bit_gen != 0
                && slot.verified_reset_gen != 0
                && bit_gen <= slot.verified_reset_gen;
            if !superseded {
                active_mask |= bit;
            }
        }
        b += 1;
    }
    if active_mask == 0 {
        // A verified cold reset already superseded every toggle in this handoff; discard only
        // the obsolete handoff without merging toggles into an empty or post-reset slot.
        return true;
    }
    let prev_toggled = if slot.pair == 0 {
        0
    } else {
        (slot.pair as u32) ^ ((slot.pair >> 32) as u32)
    };
    let mut earlier_overlap = 0u32;
    let mut b = 0usize;
    while b < 32 {
        let bit = 1u32 << b;
        if (active_mask & prev_toggled & bit) != 0 {
            let in_saved_gen = bit_saved_of(b);
            let cur_saved_gen = slot.bit_saved_gen[b];
            if in_saved_gen != 0 && (cur_saved_gen == 0 || in_saved_gen < cur_saved_gen) {
                earlier_overlap |= bit;
            }
        }
        b += 1;
    }
    let filtered_saved = (loaded_pmc & !active_mask) | (saved_pmc & active_mask);
    slot.pair =
        merge_gp104_mc_pair_with_saved_gens(slot.pair, filtered_saved, loaded_pmc, earlier_overlap);
    if slot.pair == 0 {
        slot.pair_gen = 0;
        slot.mut_gen = 0;
        slot.reset_evidence_required = false;
        slot.reset_ev_bits = 0;
        zero_gp104_mc_bit_mut_gen(&mut slot.bit_mut_gen);
        zero_gp104_mc_bit_mut_gen(&mut slot.bit_saved_gen);
    } else {
        let new_pair_gen = next_gp104_mc_pair_gen();
        let merged_toggle = (slot.pair as u32) ^ ((slot.pair >> 32) as u32);
        let mut max_mut_gen = 0u64;
        let mut b = 0usize;
        while b < 32 {
            let bit = 1u32 << b;
            if (merged_toggle & bit) == 0 {
                slot.bit_mut_gen[b] = 0;
                slot.bit_saved_gen[b] = 0;
                slot.reset_ev_bits &= !bit;
            } else if (active_mask & bit) != 0 {
                let raw_mut_gen = bit_mut_of(b);
                let raw_saved_gen = bit_saved_of(b);
                let incoming_mut_gen = if raw_mut_gen != 0 { raw_mut_gen } else { new_pair_gen };
                let incoming_saved_gen =
                    if raw_saved_gen != 0 { raw_saved_gen } else { new_pair_gen };
                slot.bit_mut_gen[b] = slot.bit_mut_gen[b].max(incoming_mut_gen);
                if (prev_toggled & bit) == 0
                    || (earlier_overlap & bit) != 0
                    || slot.bit_saved_gen[b] == 0
                {
                    slot.bit_saved_gen[b] = incoming_saved_gen;
                }
                if (reset_ev_bits & bit) != 0 {
                    slot.reset_ev_bits |= bit;
                }
            }
            if slot.bit_mut_gen[b] > max_mut_gen {
                max_mut_gen = slot.bit_mut_gen[b];
            }
            b += 1;
        }
        slot.pair_gen = new_pair_gen;
        slot.mut_gen = max_mut_gen;
        slot.reset_evidence_required = slot.reset_ev_bits != 0;
    }
    HAS_RETAINED_GP104_MC.store(true, Ordering::Release);
    true
}

/// Advances `slot.verified_reset_gen` to at least `obs_gen` and retires any
/// non-evidence-required toggles whose per-bit mutation generation is `<= obs_gen`.
/// Returns `(old_pair_gen, cleared_pair)` when `slot.pair` was non-empty before retirement.
fn retire_gp104_mc_slot_on_cold_reset(
    slot: &mut RetainedGp104McBaseline,
    obs_gen: u64,
) -> (u64, bool) {
    slot.verified_reset_gen = slot.verified_reset_gen.max(obs_gen);
    if slot.pair == 0 {
        return (0, false);
    }
    let old_pair_gen = slot.pair_gen;
    let mut saved = slot.pair as u32;
    let loaded = (slot.pair >> 32) as u32;
    let mut retire_mask = 0u32;
    let mut max_mut_gen = 0u64;
    let mut b = 0usize;
    while b < 32 {
        let bit = 1u32 << b;
        let bit_gen = slot.bit_mut_gen[b];
        if bit_gen != 0 && bit_gen <= obs_gen && (slot.reset_ev_bits & bit) == 0 {
            retire_mask |= bit;
            slot.bit_mut_gen[b] = 0;
            slot.bit_saved_gen[b] = 0;
        } else if slot.bit_mut_gen[b] > max_mut_gen {
            max_mut_gen = slot.bit_mut_gen[b];
        }
        b += 1;
    }
    if retire_mask == 0 {
        return (old_pair_gen, false);
    }
    saved = (saved & !retire_mask) | (loaded & retire_mask);
    if saved == loaded {
        slot.pair = 0;
        slot.pair_gen = 0;
        slot.mut_gen = 0;
        slot.reset_evidence_required = false;
        slot.reset_ev_bits = 0;
        zero_gp104_mc_bit_mut_gen(&mut slot.bit_mut_gen);
        zero_gp104_mc_bit_mut_gen(&mut slot.bit_saved_gen);
        (old_pair_gen, true)
    } else {
        slot.pair = (u64::from(loaded) << 32) | u64::from(saved);
        slot.pair_gen = next_gp104_mc_pair_gen();
        slot.mut_gen = max_mut_gen;
        slot.reset_evidence_required = slot.reset_ev_bits != 0;
        (old_pair_gen, false)
    }
}

fn reconcile_retained_gp104_mc_baseline_with_hooks(
    uuid: [u8; 16],
    boot0: u32,
    devinit_obs: Option<(u32, u64)>,
    module_put: fn(),
) -> Option<(u64, bool, u64, u64)> {
    if nv_rs_core::le::idx::eq(&uuid, &[0u8; 16]) {
        return None;
    }
    let cold_reset_gen =
        devinit_obs.and_then(|(word, obs_gen)| is_verified_cold_reset_word(word).then_some(obs_gen));
    let (result, need_put) = {
        let _guard = ClockRetentionGuard::lock();
        // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
        let slots = unsafe { &mut *RETAINED_GP104_MC_BASELINES.0.get() };
        if let Some(slot) = slots
            .iter_mut()
            .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
        {
            if let Some(obs_gen) = cold_reset_gen {
                let (_, cleared_pair) = retire_gp104_mc_slot_on_cold_reset(slot, obs_gen);
                if slot.pair == 0 {
                    if cleared_pair && slot.reserve_refs == 0 {
                        let pinned = slot.module_pinned;
                        reset_gp104_mc_slot(slot);
                        HAS_RETAINED_GP104_MC
                            .store(slots.iter().any(|s| s.occupied), Ordering::Release);
                        (None, pinned)
                    } else {
                        (None, false)
                    }
                } else {
                    (
                        Some((
                            slot.pair,
                            slot.reset_evidence_required,
                            slot.pair_gen,
                            slot.mut_gen,
                        )),
                        false,
                    )
                }
            } else if slot.pair == 0 {
                (None, false)
            } else {
                (
                    Some((slot.pair, slot.reset_evidence_required, slot.pair_gen, slot.mut_gen)),
                    false,
                )
            }
        } else {
            (None, false)
        }
    };
    if need_put {
        module_put();
    }
    result
}

#[cfg(test)]
fn load_retained_gp104_mc_slot_field<T>(
    uuid: [u8; 16],
    boot0: u32,
    require_pair: bool,
    f: impl FnOnce(&RetainedGp104McBaseline) -> T,
) -> Option<T> {
    if nv_rs_core::le::idx::eq(&uuid, &[0u8; 16]) {
        return None;
    }
    let _guard = ClockRetentionGuard::lock();
    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
    let slots = unsafe { &*RETAINED_GP104_MC_BASELINES.0.get() };
    slots
        .iter()
        .find(|s| gp104_mc_slot_matches(s, &uuid, boot0) && (!require_pair || s.pair != 0))
        .map(f)
}

#[cfg(test)]
fn load_retained_gp104_mc_baseline(uuid: [u8; 16], boot0: u32) -> Option<u64> {
    load_retained_gp104_mc_slot_field(uuid, boot0, true, |s| s.pair)
}

#[cfg(test)]
fn load_retained_gp104_mc_gen(uuid: [u8; 16], boot0: u32) -> Option<u64> {
    load_retained_gp104_mc_slot_field(uuid, boot0, true, |s| s.pair_gen)
}

#[cfg(test)]
fn load_retained_gp104_mc_mut_gen(uuid: [u8; 16], boot0: u32) -> Option<u64> {
    load_retained_gp104_mc_slot_field(uuid, boot0, true, |s| s.mut_gen)
}

#[cfg(test)]
fn load_retained_gp104_mc_verified_reset_gen(uuid: [u8; 16], boot0: u32) -> Option<u64> {
    load_retained_gp104_mc_slot_field(uuid, boot0, false, |s| s.verified_reset_gen)
}

#[cfg(test)]
fn load_retained_gp104_mc_bit_gens(uuid: [u8; 16], boot0: u32) -> Option<([u64; 32], [u64; 32])> {
    load_retained_gp104_mc_slot_field(uuid, boot0, true, |s| (s.bit_mut_gen, s.bit_saved_gen))
}

fn clear_retained_gp104_mc_baseline_with_hooks(
    uuid: [u8; 16],
    boot0: u32,
    claimed_gen: u64,
    release_ref: bool,
    module_put: fn(),
) {
    if nv_rs_core::le::idx::eq(&uuid, &[0u8; 16]) {
        return;
    }
    let need_put = {
        let _guard = ClockRetentionGuard::lock();
        // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
        let slots = unsafe { &mut *RETAINED_GP104_MC_BASELINES.0.get() };
        if let Some(slot) = slots
            .iter_mut()
            .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
        {
            if claimed_gen != 0 && slot.pair_gen == claimed_gen {
                slot.pair = 0;
                slot.pair_gen = 0;
                slot.mut_gen = 0;
                slot.reset_evidence_required = false;
                slot.reset_ev_bits = 0;
                zero_gp104_mc_bit_mut_gen(&mut slot.bit_mut_gen);
                zero_gp104_mc_bit_mut_gen(&mut slot.bit_saved_gen);
            }
            if release_ref {
                slot.reserve_refs = slot.reserve_refs.saturating_sub(1);
            }
            if slot.pair == 0 && slot.reserve_refs == 0 {
                let pinned = slot.module_pinned;
                reset_gp104_mc_slot(slot);
                HAS_RETAINED_GP104_MC.store(slots.iter().any(|s| s.occupied), Ordering::Release);
                pinned
            } else {
                false
            }
        } else {
            false
        }
    };
    if need_put {
        module_put();
    }
}

fn clear_retained_gp104_mc_baseline(
    uuid: [u8; 16],
    boot0: u32,
    claimed_gen: u64,
    release_ref: bool,
) {
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid,
        boot0,
        claimed_gen,
        release_ref,
        real_gv100_module_put,
    );
}

#[cfg(test)]
pub(crate) fn fixture_gp104_pre_post_devinit(guard: &LockedGpuRegisters) -> Option<u32> {
    // SAFETY: `guard` holds register I/O on a live `KernelGpu`.
    unsafe { (*guard.registers.gpu.raw.as_ptr()).gp104_pre_post_devinit.get() }
}

#[cfg(test)]
pub(crate) fn fixture_gp104_seed_cached_posted_and_imported_mc(
    guard: &LockedGpuRegisters,
    uuid: [u8; 16],
    boot0: u32,
    pair: u64,
) -> bool {
    let posted_word = nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT;
    // SAFETY: `guard` holds register I/O on a live `KernelGpu`.
    unsafe {
        let gpu = &*guard.registers.gpu.raw.as_ptr();
        let pre_gen = current_gp104_mc_pair_gen();
        gpu.gp104_pre_post_devinit.set(Some(posted_word));
        gpu.gp104_pre_post_devinit_gen.set(pre_gen);
        gpu.gp104_devinit_posted.set(Some(true));
        if !fixture_seed_gp104_mc_baseline(uuid, boot0, pair) {
            return false;
        }
        let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap_or(0);
        let mut_gen = load_retained_gp104_mc_mut_gen(uuid, boot0).unwrap_or(0);
        gpu.gp104_mc_baseline.store(pair, Ordering::Release);
        gpu.gp104_mc_claimed_gen.store(pair_gen, Ordering::Release);
        gpu.gp104_mc_mut_gen.store(mut_gen, Ordering::Release);
        gpu.gp104_mc_reset_evidence_required
            .store(false, Ordering::Release);
        gpu.gp104_mc_local_dirty.store(false, Ordering::Release);
        gpu.gp104_mc_probe_reconcile_inconclusive
            .store(false, Ordering::Release);
        true
    }
}

#[cfg(test)]
pub(crate) fn fixture_gp104_local_mc_baseline(guard: &LockedGpuRegisters) -> Option<(u32, u32)> {
    guard.registers.gpu.gp104_mc_baseline()
}

#[cfg(test)]
pub(crate) fn fixture_seed_gp104_mc_baseline(uuid: [u8; 16], boot0: u32, pair: u64) -> bool {
    let ok =
        reserve_gp104_mc_slot_with_hooks(uuid, boot0, real_gv100_module_get, real_gv100_module_put)
            && retain_gp104_mc_baseline_for_identity(Some(uuid), boot0, pair, 0, false);
    if ok {
        // Drop the seed's reservation ref so retirement exercises the `reserve_refs == 0`
        // slot-free + module-unpin path.
        release_unused_gp104_mc_slot_with_hooks(uuid, boot0, real_gv100_module_put);
    }
    ok
}

#[cfg(test)]
pub(crate) fn fixture_clear_gp104_mc_baseline(uuid: [u8; 16], boot0: u32) {
    let pair_gen = load_retained_gp104_mc_gen(uuid, boot0).unwrap_or(0);
    clear_retained_gp104_mc_baseline_with_hooks(
        uuid,
        boot0,
        pair_gen,
        false,
        real_gv100_module_put,
    );
}

#[cfg(test)]
pub(crate) fn fixture_has_gp104_mc_baseline(uuid: [u8; 16], boot0: u32) -> bool {
    load_retained_gp104_mc_baseline(uuid, boot0).is_some()
}

/// Latches the first Devinit word seen before any POST alongside the current GP104 MC
/// pair generation snapshot so cached pre-POST words cannot retire pairs published later.
fn latch_gp104_pre_post_devinit(gpu: &KernelGpu, word: u32, obs_gen: u64) {
    if gpu.gp104_pre_post_devinit.get().is_none() {
        gpu.gp104_pre_post_devinit.set(Some(word));
        gpu.gp104_pre_post_devinit_gen.set(obs_gen);
    }
}

/// Retires locally mutated GP104 MC toggles that do not require reset evidence and whose
/// per-bit mutation generation is no newer than `obs_gen`. Also retires eligible toggles from
/// the matching retained slot (advancing `verified_reset_gen` and updating `claimed_gen` if the
/// binding claimed the prior generation) so a subsequent dirty handoff cannot merge superseded
/// toggles back into the slot. Updates `local_pair`, `LOCAL_GP104_MC_BIT_GENS`,
/// `local_reset_ev_bits`, `local_mut_gen`, `local_dirty`, and the combined `baseline` /
/// `mut_gen_field` / `reset_ev_flag` together while preserving any imported retained toggles
/// that are still protected by reset evidence or a newer generation.
#[allow(clippy::too_many_arguments)]
fn retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
    baseline: &AtomicU64,
    reset_ev_flag: &AtomicBool,
    claimed_gen: &AtomicU64,
    mut_gen_field: &AtomicU64,
    local_dirty: &AtomicBool,
    local_pair: &AtomicU64,
    local_mut_gen: &AtomicU64,
    local_reset_ev_bits: &AtomicU32,
    owner_gen: u64,
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    obs_gen: u64,
    module_put: fn(),
) -> u32 {
    let cur_local_pair = local_pair.load(Ordering::Acquire);
    let local_saved = cur_local_pair as u32;
    let local_loaded = (cur_local_pair >> 32) as u32;
    let local_toggle = local_saved ^ local_loaded;
    let (cur_ev_bits, fallback_mut_gen) = if local_toggle != 0 {
        (
            local_reset_ev_bits.load(Ordering::Acquire),
            local_mut_gen.load(Ordering::Acquire),
        )
    } else {
        (0, 0)
    };

    let (retire_mask, need_put) = {
        let _guard = ClockRetentionGuard::lock();
        let (
            retire_mask,
            max_local_mut_gen,
            surviving_local_saved,
            surviving_local_toggle,
            next_ev_bits,
        ) = if local_toggle != 0 {
            // SAFETY: `ClockRetentionGuard` serializes all access to `LOCAL_GP104_MC_BIT_GENS`.
            let entries = unsafe { &mut *LOCAL_GP104_MC_BIT_GENS.0.get() };
            let mut entry_opt = if owner_gen != 0 {
                entries.iter_mut().find(|e| e.owner_gen == owner_gen)
            } else {
                None
            };
            let mut retire_mask = 0u32;
            let mut max_local_mut_gen = 0u64;
            let mut b = 0usize;
            while b < 32 {
                let bit = 1u32 << b;
                if (local_toggle & bit) != 0 {
                    let bit_gen = match entry_opt {
                        Some(ref entry) => entry.bit_mut_gen[b],
                        None => fallback_mut_gen,
                    };
                    if bit_gen != 0 && bit_gen <= obs_gen && (cur_ev_bits & bit) == 0 {
                        retire_mask |= bit;
                        if let Some(ref mut entry) = entry_opt {
                            entry.bit_mut_gen[b] = 0;
                            entry.bit_saved_gen[b] = 0;
                        }
                    } else if bit_gen > max_local_mut_gen {
                        max_local_mut_gen = bit_gen;
                    }
                } else if let Some(ref mut entry) = entry_opt {
                    entry.bit_mut_gen[b] = 0;
                    entry.bit_saved_gen[b] = 0;
                }
                b += 1;
            }
            let (surviving_saved, surviving, next_ev) = if retire_mask != 0 {
                let next_local_saved =
                    (local_saved & !retire_mask) | (local_loaded & retire_mask);
                let next_local_pair = if next_local_saved == local_loaded {
                    0
                } else {
                    (u64::from(local_loaded) << 32) | u64::from(next_local_saved)
                };
                let surviving = if next_local_pair == 0 {
                    0
                } else {
                    next_local_saved ^ local_loaded
                };
                let next_ev = cur_ev_bits & surviving;
                local_pair.store(next_local_pair, Ordering::Release);
                local_reset_ev_bits.store(next_ev, Ordering::Release);
                if next_local_pair == 0 {
                    if let Some(entry) = entry_opt {
                        entry.owner_gen = 0;
                        zero_gp104_mc_bit_mut_gen(&mut entry.bit_mut_gen);
                        zero_gp104_mc_bit_mut_gen(&mut entry.bit_saved_gen);
                    }
                    local_mut_gen.store(0, Ordering::Release);
                    local_dirty.store(false, Ordering::Release);
                } else {
                    local_mut_gen.store(max_local_mut_gen, Ordering::Release);
                }
                (next_local_saved, surviving, next_ev)
            } else {
                (local_saved, local_toggle, cur_ev_bits & local_toggle)
            };
            (
                retire_mask,
                max_local_mut_gen,
                surviving_saved,
                surviving,
                next_ev,
            )
        } else {
            (0, 0, 0, 0, 0)
        };
        let cur_baseline = baseline.load(Ordering::Acquire);
        let cur_claimed = claimed_gen.load(Ordering::Acquire);
        let mut need_put = false;
        let (protected_mask, imported_reset_ev, imported_mut_gen) =
            match silicon_uuid.filter(|u| !nv_rs_core::le::idx::eq(u, &[0u8; 16])) {
                Some(uuid) => {
                    // SAFETY: `ClockRetentionGuard` serializes all access to `RETAINED_GP104_MC_BASELINES`.
                    let slots = unsafe { &mut *RETAINED_GP104_MC_BASELINES.0.get() };
                    match slots
                        .iter_mut()
                        .find(|s| gp104_mc_slot_matches(s, &uuid, boot0))
                    {
                        Some(slot) => {
                            let (old_pair_gen, cleared_pair) =
                                retire_gp104_mc_slot_on_cold_reset(slot, obs_gen);
                            if cur_claimed != 0
                                && old_pair_gen != 0
                                && cur_claimed == old_pair_gen
                                && slot.pair_gen != old_pair_gen
                            {
                                claimed_gen.store(slot.pair_gen, Ordering::Release);
                            }
                            if slot.pair != 0 {
                                if cur_claimed != 0 {
                                    let imp_toggle =
                                        (slot.pair as u32) ^ ((slot.pair >> 32) as u32);
                                    let mut prot = 0u32;
                                    let mut i = 0usize;
                                    while i < 32 {
                                        let bit = 1u32 << i;
                                        if (imp_toggle & bit) != 0
                                            && ((slot.reset_ev_bits & bit) != 0
                                                || slot.bit_mut_gen[i] == 0
                                                || slot.bit_mut_gen[i] > obs_gen)
                                        {
                                            prot |= bit;
                                        }
                                        i += 1;
                                    }
                                    (prot, slot.reset_evidence_required, slot.mut_gen)
                                } else {
                                    (0, false, 0)
                                }
                            } else {
                                if cleared_pair && slot.reserve_refs == 0 {
                                    need_put = slot.module_pinned;
                                    reset_gp104_mc_slot(slot);
                                    HAS_RETAINED_GP104_MC.store(
                                        slots.iter().any(|s| s.occupied),
                                        Ordering::Release,
                                    );
                                }
                                (0, false, 0)
                            }
                        }
                        None if cur_claimed != 0 => (
                            0,
                            reset_ev_flag.load(Ordering::Acquire),
                            mut_gen_field.load(Ordering::Acquire),
                        ),
                        None => (0, false, 0),
                    }
                }
                None if cur_claimed != 0 => (
                    (cur_baseline as u32) ^ ((cur_baseline >> 32) as u32),
                    reset_ev_flag.load(Ordering::Acquire),
                    mut_gen_field.load(Ordering::Acquire),
                ),
                None => (0, false, 0),
            };
        let keep_mask = surviving_local_toggle | protected_mask;
        let base_toggle = (cur_baseline as u32) ^ ((cur_baseline >> 32) as u32);
        let base_retire_mask = base_toggle & !keep_mask;
        let local_only_mask = surviving_local_toggle & !protected_mask;
        if (base_retire_mask != 0 || local_only_mask != 0) && cur_baseline != 0 {
            let mut base_saved = cur_baseline as u32;
            let mut base_loaded = (cur_baseline >> 32) as u32;
            if base_retire_mask != 0 {
                base_saved = (base_saved & !base_retire_mask) | (base_loaded & base_retire_mask);
            }
            if local_only_mask != 0 {
                base_saved =
                    (base_saved & !local_only_mask) | (surviving_local_saved & local_only_mask);
                base_loaded = (base_loaded & !local_only_mask)
                    | ((!surviving_local_saved) & local_only_mask);
            }
            let next_baseline = if base_saved == base_loaded {
                0
            } else {
                (u64::from(base_loaded) << 32) | u64::from(base_saved)
            };
            baseline.store(next_baseline, Ordering::Release);
            if next_baseline == 0 {
                mut_gen_field.store(0, Ordering::Release);
                reset_ev_flag.store(false, Ordering::Release);
            } else {
                mut_gen_field.store(max_local_mut_gen.max(imported_mut_gen), Ordering::Release);
                reset_ev_flag.store(next_ev_bits != 0 || imported_reset_ev, Ordering::Release);
            }
        }
        (retire_mask, need_put)
    };
    if need_put {
        module_put();
    }
    retire_mask
}

#[allow(clippy::too_many_arguments)]
fn retire_local_gp104_mc_fields_on_cold_reset(
    baseline: &AtomicU64,
    reset_ev_flag: &AtomicBool,
    claimed_gen: &AtomicU64,
    mut_gen_field: &AtomicU64,
    local_dirty: &AtomicBool,
    local_pair: &AtomicU64,
    local_mut_gen: &AtomicU64,
    local_reset_ev_bits: &AtomicU32,
    owner_gen: u64,
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    obs_gen: u64,
) -> u32 {
    retire_local_gp104_mc_fields_on_cold_reset_with_hooks(
        baseline,
        reset_ev_flag,
        claimed_gen,
        mut_gen_field,
        local_dirty,
        local_pair,
        local_mut_gen,
        local_reset_ev_bits,
        owner_gen,
        silicon_uuid,
        boot0,
        obs_gen,
        real_gv100_module_put,
    )
}

/// Replaces any cached pre-POST word and generation when a verified cold-reset word is
/// observed, clears cached POST-complete state, and retires eligible local MC toggles so
/// subsequent loads on the same binding do not merge into pre-reset state.
fn record_gp104_cold_reset_if_verified(gpu: &KernelGpu, word: u32, obs_gen: u64) -> bool {
    if is_verified_cold_reset_word(word) {
        gpu.gp104_pre_post_devinit.set(Some(word));
        gpu.gp104_pre_post_devinit_gen.set(obs_gen);
        gpu.gp104_devinit_posted.set(Some(false));
        let _ = retire_local_gp104_mc_fields_on_cold_reset(
            &gpu.gp104_mc_baseline,
            &gpu.gp104_mc_reset_evidence_required,
            &gpu.gp104_mc_claimed_gen,
            &gpu.gp104_mc_mut_gen,
            &gpu.gp104_mc_local_dirty,
            &gpu.gp104_mc_local_pair,
            &gpu.gp104_mc_local_mut_gen,
            &gpu.gp104_mc_local_reset_ev_bits,
            gpu.gp104_owner_gen,
            gpu.gp104_silicon_uuid.get(),
            gpu.boot.boot0,
            obs_gen,
        );
        true
    } else {
        false
    }
}

fn pre_post_observation(gpu: &KernelGpu) -> Option<(u32, u64)> {
    gpu.gp104_pre_post_devinit
        .get()
        .map(|word| (word, gpu.gp104_pre_post_devinit_gen.get()))
}

/// Records a verified Devinit word as this binding's POST observation. The first word seen
/// before any POST is also latched in `gp104_pre_post_devinit` (with its generation snapshot)
/// so reserve-time MC reconciliation still sees a pre-POST cold reset after POST sets the flag.
fn observe_gp104_devinit_word(gpu: &KernelGpu, word: u32, obs_gen: u64) {
    if gpu.gp104_devinit_posted.get().is_none() {
        latch_gp104_pre_post_devinit(gpu, word, obs_gen);
    }
    gpu.gp104_devinit_posted.set(Some(
        word & nv_rs_core::gpu::vbios_devinit::DEVINIT_COMPLETED_BIT != 0,
    ));
}

/// Devinit observation for reserve-time MC reconciliation: a pre-POST observation wins over a
/// live read because POST may have already cleared the reset word the retained pair depends on,
/// unless the live observation is a verified cold-reset word at the same or newer generation (so
/// a cached POST-complete word never masks a subsequent cold reset).
fn gp104_mc_reconcile_devinit_word(
    pre_post: Option<(u32, u64)>,
    live: Option<(u32, u64)>,
) -> Option<(u32, u64)> {
    match (pre_post, live) {
        (Some((_, pre_gen)), Some((live_w, live_gen)))
            if is_verified_cold_reset_word(live_w) && live_gen >= pre_gen =>
        {
            Some((live_w, live_gen))
        }
        _ => pre_post.or(live),
    }
}

/// Whether `reserve_gp104_mc_baseline_slot` should reconcile against the retained slot
/// before MC load: always when probe reconciliation was inconclusive, whenever an imported
/// (non-dirty) baseline is held (even if a peer cleared the last retained slot), or whenever
/// any retained slot exists and this binding has no local pair yet.
fn should_reconcile_gp104_mc_on_reserve(
    probe_inconclusive: bool,
    has_retained: bool,
    local_baseline: u64,
    local_dirty: bool,
) -> bool {
    probe_inconclusive
        || (has_retained && local_baseline == 0)
        || (local_baseline != 0 && !local_dirty)
}

fn merge_gp104_mc_atomic_returning(slot: &AtomicU64, saved_pmc: u32, loaded_pmc: u32) -> u64 {
    let mut cur = slot.load(Ordering::Acquire);
    loop {
        let next = merge_gp104_mc_pair(cur, saved_pmc, loaded_pmc);
        match slot.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return next,
            Err(actual) => cur = actual,
        }
    }
}

fn merge_gp104_mc_atomic(slot: &AtomicU64, saved_pmc: u32, loaded_pmc: u32) {
    let _ = merge_gp104_mc_atomic_returning(slot, saved_pmc, loaded_pmc);
}

#[allow(clippy::too_many_arguments)]
fn record_gp104_mc_baseline_fields(
    baseline: &AtomicU64,
    reset_ev_flag: &AtomicBool,
    mut_gen_field: &AtomicU64,
    local_dirty: &AtomicBool,
    local_pair: &AtomicU64,
    local_mut_gen: &AtomicU64,
    local_reset_ev_bits: &AtomicU32,
    owner_gen: u64,
    saved_pmc: u32,
    loaded_pmc: u32,
    requires_reset_evidence: bool,
) {
    let incoming_toggle = saved_pmc ^ loaded_pmc;
    if incoming_toggle != 0 {
        let mut_gen = next_gp104_mc_pair_gen();
        if requires_reset_evidence {
            reset_ev_flag.store(true, Ordering::Release);
            local_reset_ev_bits.fetch_or(incoming_toggle, Ordering::AcqRel);
        }
        mut_gen_field.fetch_max(mut_gen, Ordering::AcqRel);
        local_mut_gen.fetch_max(mut_gen, Ordering::AcqRel);
        let merged = merge_gp104_mc_atomic_returning(local_pair, saved_pmc, loaded_pmc);
        let merged_toggle = (merged as u32) ^ ((merged >> 32) as u32);
        local_reset_ev_bits.fetch_and(merged_toggle, Ordering::AcqRel);
        record_local_gp104_mc_bit_gens(owner_gen, merged_toggle, incoming_toggle, mut_gen);
        local_dirty.store(true, Ordering::Release);
    }
    merge_gp104_mc_atomic(baseline, saved_pmc, loaded_pmc);
}

/// Hands off a locally mutated GP104 MC baseline on `close_resources`, or discards an
/// imported-only baseline without republishing or failing close if another binding already
/// restored and cleared it. Only locally recorded toggle contributions (`local_pair`) are
/// merged into the retained slot, each carrying its own per-bit generation and reset-evidence
/// bit so imported and distinct local toggles never taint one another.
#[allow(clippy::too_many_arguments)]
fn handoff_gp104_mc_baseline_on_close_with_hooks(
    baseline: &AtomicU64,
    local_dirty: &AtomicBool,
    reset_ev_flag: &AtomicBool,
    inconclusive: &AtomicBool,
    claimed_gen: &AtomicU64,
    local_mut_gen: &AtomicU64,
    local_pair: &AtomicU64,
    local_mut_gen_only: &AtomicU64,
    local_reset_ev_bits: &AtomicU32,
    slot_reserved: &AtomicBool,
    owner_gen: u64,
    silicon_uuid: Option<[u8; 16]>,
    boot0: u32,
    module_get: fn() -> bool,
    module_put: fn(),
) -> Result<(), i32> {
    let pending_mc = baseline.load(Ordering::Acquire);
    let dirty = local_dirty.load(Ordering::Acquire);
    let local_pending_mc = local_pair.load(Ordering::Acquire);
    if dirty && local_pending_mc != 0 {
        let pending_reset_ev_bits = local_reset_ev_bits.load(Ordering::Acquire);
        let pending_mut_gen = local_mut_gen_only.load(Ordering::Acquire);
        let retained = retain_gp104_mc_baseline_with_bits_for_identity(
            silicon_uuid,
            boot0,
            local_pending_mc,
            owner_gen,
            pending_mut_gen,
            pending_reset_ev_bits,
        );
        if !retained {
            // Never free the only copy of an unrestored GP104 NV_PMC_ENABLE baseline.
            return Err(-5);
        }
        // Pin only when an unrestored pair actually remains in the slot and must outlive
        // this binding. During module exit `module_get` refuses; do not fail `close_resources`
        // into an infinite retry loop when that happens.
        if let Some(uuid) = silicon_uuid {
            let _ = pin_gp104_mc_slot_with_hooks(uuid, boot0, true, module_get, module_put);
        }
    }
    if pending_mc != 0 || dirty || local_pending_mc != 0 {
        // Either the retained slot now owns our locally mutated pair, or this binding
        // only imported a retained pair without mutating NV_PMC_ENABLE (so another binding
        // may already have restored and cleared it). Clear local copies so cleanup retries
        // cannot republish an obsolete pair or fail close after a peer cleared it.
        baseline.store(0, Ordering::Release);
        local_dirty.store(false, Ordering::Release);
        reset_ev_flag.store(false, Ordering::Release);
        inconclusive.store(false, Ordering::Release);
        claimed_gen.store(0, Ordering::Release);
        local_mut_gen.store(0, Ordering::Release);
        local_pair.store(0, Ordering::Release);
        local_mut_gen_only.store(0, Ordering::Release);
        clear_local_gp104_mc_bit_gens(owner_gen);
        local_reset_ev_bits.store(0, Ordering::Release);
    }
    if slot_reserved.swap(false, Ordering::AcqRel)
        && let Some(uuid) = silicon_uuid
    {
        release_unused_gp104_mc_slot_with_hooks(uuid, boot0, module_put);
    }
    Ok(())
}

/// Reconciles a GP104 MC baseline against the retained slot and (when readable) a Devinit
/// word, retiring both local and retained state only when the reset-evidence rule and
/// observation generation permit it. When `reconcile_word` is `None` and `inconclusive` is
/// set, both copies and the inconclusive flag are preserved; when `inconclusive` is clear,
/// a readable word is not required to import or refresh a newer retained generation.
/// Locally mutated obligations are never overwritten or cleared by reconciliation.
#[allow(clippy::too_many_arguments)]
fn reconcile_gp104_mc_baseline_fields_with_hooks(
    baseline: &AtomicU64,
    reset_ev_flag: &AtomicBool,
    inconclusive: &AtomicBool,
    claimed_gen: &AtomicU64,
    local_mut_gen: &AtomicU64,
    local_dirty: &AtomicBool,
    uuid: [u8; 16],
    boot0: u32,
    reconcile_word: Option<(u32, u64)>,
    module_put: fn(),
) {
    let is_inconclusive = inconclusive.load(Ordering::Acquire);
    if reconcile_word.is_none() && is_inconclusive {
        return;
    }
    let local_reset_ev = reset_ev_flag.load(Ordering::Acquire);
    let is_local_dirty = local_dirty.load(Ordering::Acquire);
    match reconcile_retained_gp104_mc_baseline_with_hooks(
        uuid,
        boot0,
        reconcile_word,
        module_put,
    ) {
        Some((pair, reset_ev, pair_gen, mut_gen)) => {
            let cur_baseline = baseline.load(Ordering::Acquire);
            let cur_claimed = claimed_gen.load(Ordering::Acquire);
            if cur_baseline == 0 {
                if reset_ev {
                    reset_ev_flag.store(true, Ordering::Release);
                }
                claimed_gen.store(pair_gen, Ordering::Release);
                local_mut_gen.store(mut_gen, Ordering::Release);
                baseline.store(pair, Ordering::Release);
            } else if !is_local_dirty && pair_gen > cur_claimed {
                reset_ev_flag.store(reset_ev, Ordering::Release);
                claimed_gen.store(pair_gen, Ordering::Release);
                local_mut_gen.store(mut_gen, Ordering::Release);
                baseline.store(pair, Ordering::Release);
            } else if reset_ev && cur_claimed == pair_gen {
                reset_ev_flag.store(true, Ordering::Release);
                local_mut_gen.fetch_max(mut_gen, Ordering::AcqRel);
            }
        }
        None => {
            if !is_local_dirty && baseline.load(Ordering::Acquire) != 0 {
                let cur_claimed = claimed_gen.load(Ordering::Acquire);
                let cleared_by_peer = !is_inconclusive || cur_claimed != 0;
                let retired_by_cold_reset = !local_reset_ev
                    && reconcile_word.is_some_and(|(word, obs_gen)| {
                        let cur_mut = local_mut_gen.load(Ordering::Acquire);
                        let retire_gen = if cur_mut != 0 { cur_mut } else { cur_claimed };
                        is_verified_cold_reset_word(word) && retire_gen <= obs_gen
                    });
                if cleared_by_peer || retired_by_cold_reset {
                    baseline.store(0, Ordering::Release);
                    claimed_gen.store(0, Ordering::Release);
                    local_mut_gen.store(0, Ordering::Release);
                    reset_ev_flag.store(false, Ordering::Release);
                }
            }
        }
    }
    if is_inconclusive {
        inconclusive.store(false, Ordering::Release);
    }
}

/// Reads `REG_DEVINIT_COMPLETED` (`0x2240c`) paired with a `NEXT_GP104_MC_PAIR_GEN - 1`
/// snapshot taken immediately before the read, so any retained pair published concurrently
/// with or after this observation carries a strictly greater `pair_gen`.
unsafe fn read_verified_devinit_observation(pci: *mut c_void) -> Option<(u32, u64)> {
    let obs_gen = current_gp104_mc_pair_gen();
    // SAFETY: caller guarantees `pci` is a live PCI token.
    unsafe { read_verified_devinit_word(pci) }.map(|word| (word, obs_gen))
}
