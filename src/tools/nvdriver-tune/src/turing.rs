//! Per-board NVML VF offsets. No PLL, voltage, power-limit or P-state writes.
//!
//! Raising offsets after calibration and rolling them back after faults is stock divergence SD-1962.
use std::{io, path::Path};

use crate::bench::ProbeOutcome;
use crate::calibrate::TuneBackend;
use crate::gpu::{DiscoveredGpu, GpuFamily};
use crate::profile::{now_epoch, ClockDomain, ProfileStatus, ProfileStore, VfProfile};

const DOMAINS: [ClockDomain; 2] = [ClockDomain::Gpc, ClockDomain::Hbm];
const STOCK: [u16; 2] = [0, 0];

pub(crate) const BOOT_OFFSETS: [&str; 2] = ["gpc_clk_offset_mhz", "mem_clk_offset_mhz"];

pub fn operator_limits() -> [u16; 2] {
    let policy = std::fs::read_to_string("/etc/default/nvdriver-tune").unwrap_or_default();
    limits_from(&policy, |key| std::env::var_os(key).map(|v| v.into_string().unwrap_or_default()))
}

fn limits_from(policy: &str, lookup: impl Fn(&str) -> Option<String>) -> [u16; 2] {
    ["NVDRIVER_TU102_CORE_MAX_MHZ", "NVDRIVER_TU102_MEM_MAX_MHZ"].map(|key| {
        let saved = policy
            .lines()
            .rev()
            .filter_map(|l| l.split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map_or("", |(_, v)| v.trim());
        lookup(key).as_deref().unwrap_or(saved).parse().unwrap_or(0)
    })
}

pub trait VfControl {
    fn vbios(&self) -> &str;
    fn current(&self, domain: usize) -> Option<i32>;
    fn bounds(&self, domain: usize) -> Option<(i32, i32)>;
    fn write(&self, domain: usize, mhz: u16) -> io::Result<()>;
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum VfAction {
    Apply,
    Calibrate { force: bool },
    Reset,
    Fault,
}

fn readback(dev: &dyn VfControl, index: usize) -> io::Result<i32> {
    dev.current(index)
        .ok_or_else(|| io::Error::other("VF offset readback unavailable"))
}

fn set_verified(dev: &dyn VfControl, index: usize, target: u16) -> io::Result<()> {
    dev.write(index, target)?;
    if readback(dev, index)? != i32::from(target) {
        return Err(io::Error::other("VF offset readback mismatch"));
    }
    Ok(())
}

// Only undo our own writes. A zero is already restored; a different live
// offset may belong to the operator. Try both domains even if one fails.
fn restore(dev: &dyn VfControl, owned: [u16; 2]) -> io::Result<()> {
    let mut result = Ok(());
    for (i, value) in owned.into_iter().enumerate() {
        if value == 0 {
            continue;
        }
        let reset = match readback(dev, i) {
            Ok(0) => Ok(()),
            Ok(v) if v == i32::from(value) => set_verified(dev, i, 0),
            Ok(_) => Err(io::Error::other(
                "VF offset changed externally; refusing to overwrite it",
            )),
            Err(e) => Err(e),
        };
        result = result.and(reset);
    }
    result
}

fn persist(
    store: &mut ProfileStore,
    path: &Path,
    id: &str,
    vf: Option<VfProfile>,
    status: ProfileStatus,
) -> io::Result<()> {
    persist_profiles(store, path, id, vf, status, None)
}

fn persist_profiles(
    store: &mut ProfileStore,
    path: &Path,
    id: &str,
    vf: Option<VfProfile>,
    status: ProfileStatus,
    current: Option<&DiscoveredGpu>,
) -> io::Result<()> {
    let p = store
        .profiles
        .get_mut(id)
        .ok_or_else(|| io::Error::other("missing TU102 profile"))?;
    let previous = p.clone();
    p.vf = vf;
    p.status = status;
    p.updated_epoch = now_epoch();
    // Commit the verified board's demotion with the removal of its old journal.
    let alias = current.filter(|gpu| gpu.id != id).and_then(|gpu| {
        let entry = store.profiles.entry(gpu.id.clone());
        let old = match entry {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let profile = entry.get_mut();
                if profile.uuid != gpu.uuid || profile.family != gpu.family
                    || profile.pci_device != gpu.pci_device || profile.vf.is_some()
                {
                    return None;
                }
                let old = profile.clone();
                profile.status = status;
                profile.updated_epoch = now_epoch();
                Some(old)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                let profile = entry.insert(crate::profile::GpuProfile::new_for_gpu(gpu));
                profile.status = status;
                None
            }
        };
        Some((&gpu.id, old))
    });
    store.save_atomic_classified(path).map_err(|e| {
        if !e.committed_rename {
            store.profiles.insert(id.to_owned(), previous);
            if let Some((key, old)) = alias {
                if let Some(old) = old {
                    store.profiles.insert(key.clone(), old);
                } else {
                    store.profiles.remove(key);
                }
            }
        }
        e.io_error
    })
}

fn unique_device<B: TuneBackend>(backend: &B, gpu: &DiscoveredGpu) -> bool {
    let devices = backend.discover_gpus();
    devices.contains(gpu) && devices
        .iter()
        .filter(|g| g.id == gpu.id || g.uuid == gpu.uuid)
        .count() == 1
}

fn idle<B: TuneBackend>(backend: &B, gpu: &DiscoveredGpu) -> bool {
    unique_device(backend, gpu) && !backend.is_gpu_busy(gpu)
}

fn measure<B: TuneBackend>(
    backend: &mut B,
    gpu: &DiscoveredGpu,
    domain: ClockDomain,
) -> io::Result<Option<(u32, f32)>> {
    if !idle(backend, gpu) {
        return Ok(None);
    }
    let mut peak = 0;
    let outcome = backend.probe_vf(gpu, domain, &mut peak);
    match outcome {
        ProbeOutcome::Passed { metric } if peak != 0 && metric.is_finite() && metric > 0.0 => {
            backend.settle_vf(gpu);
            Ok(Some((peak, metric)))
        }
        ProbeOutcome::Failed { reason } | ProbeOutcome::TimedOut { reason } => {
            Err(io::Error::other(reason))
        }
        other => {
            eprintln!(
                "nvdriver-tune: {} VF probe inconclusive: {other:?}",
                gpu.bdf
            );
            Ok(None)
        }
    }
}

fn raise<B: TuneBackend>(
    backend: &mut B,
    gpu: &DiscoveredGpu,
    dev: &dyn VfControl,
    target: [u16; 2],
    store: &mut ProfileStore,
    path: &Path,
    attempted: &mut [u16; 2],
) -> io::Result<bool> {
    check_pair(dev, STOCK)?;
    for (i, value) in target.into_iter().enumerate() {
        if value == 0 {
            continue;
        }
        if !unique_device(backend, gpu)
            || readback(dev, i)? != 0
            || !dev
                .bounds(i)
                .is_some_and(|(lo, hi)| lo <= 0 && hi >= i32::from(value))
        {
            return Err(io::Error::other(
                "GPU changed or offset no longer available",
            ));
        }
        if backend.is_gpu_busy(gpu) {
            return Ok(false);
        }
        // Journal only the next setter and previously attempted domains.
        let mut intent = *attempted;
        intent[i] = value;
        let journal = |mhz, uncertain| {
            (mhz != STOCK).then(|| VfProfile {
                vbios: dev.vbios().to_owned(),
                mhz,
                pending: true,
                uncertain,
            })
        };
        persist(store, path, &gpu.id, journal(intent, Some(i)), ProfileStatus::Failed)?;
        let live = readback(dev, i);
        let fault = backend.vf_fault(gpu);
        if fault || !matches!(live, Ok(0)) || !unique_device(backend, gpu) {
            persist(store, path, &gpu.id, journal(*attempted, None), ProfileStatus::Failed)?;
            live?;
            return Err(io::Error::other("GPU, fault state or VF offset changed before setter"));
        }
        if backend.is_gpu_busy(gpu) {
            persist(store, path, &gpu.id, journal(*attempted, None), ProfileStatus::Failed)?;
            return Ok(false);
        }
        *attempted = intent;
        let result = set_verified(dev, i, value);
        // Even a failed setter can have changed the hardware.
        persist(store, path, &gpu.id, journal(intent, None), ProfileStatus::Failed)?;
        result?;
    }
    check_pair(dev, target)?;
    Ok(true)
}

fn check_pair(dev: &dyn VfControl, target: [u16; 2]) -> io::Result<()> {
    for (i, value) in target.into_iter().enumerate() {
        if readback(dev, i)? != i32::from(value) {
            return Err(io::Error::other("paired VF readback mismatch"));
        }
    }
    Ok(())
}

fn verify_pair<B: TuneBackend>(
    backend: &mut B,
    gpu: &DiscoveredGpu,
    dev: &dyn VfControl,
    target: [u16; 2],
    baseline: &[(u32, f32); 2],
) -> io::Result<Option<f32>> {
    let mut score = 0.0;
    let mut improved = true;
    for (i, domain) in DOMAINS.into_iter().enumerate() {
        if target[i] == 0 {
            continue;
        }
        let Some((peak, metric)) = measure(backend, gpu, domain)? else {
            return Ok(None);
        };
        if peak <= baseline[i].0 || metric <= baseline[i].1 {
            improved = false;
        } else {
            score += metric / baseline[i].1 - 1.0;
        }
    }
    check_pair(dev, target)?;
    Ok(idle(backend, gpu).then_some(if improved { score } else { 0.0 }))
}

pub(crate) fn manage<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    path: Option<&Path>,
    gpu: &DiscoveredGpu,
    action: VfAction,
) -> io::Result<bool> {
    match manage_board(backend, store, path, gpu, action) {
        Err(e)
            if backend.watching() && matches!(action, VfAction::Apply | VfAction::Calibrate { .. }) =>
        {
            eprintln!("nvdriver-tune: {} VF recovery deferred: {e}", gpu.bdf);
            Ok(false)
        }
        result => result,
    }
}

fn manage_board<B: TuneBackend>(
    backend: &mut B,
    store: &mut ProfileStore,
    path: Option<&Path>,
    gpu: &DiscoveredGpu,
    action: VfAction,
) -> io::Result<bool> {
    // No durable journal means no VF writes, including dry-run.
    let Some(path) = path else {
        return Ok(false);
    };
    let mut records = store.profiles.values().filter(|p| {
        p.vf.is_some() && gpu.uuid.is_some() && p.uuid == gpu.uuid
    });
    let id = records.next().map_or_else(|| gpu.id.clone(), |p| p.id.clone());
    if records.next().is_some() {
        return Err(io::Error::other("ambiguous VF records for GPU UUID"));
    }
    let Some(profile) = store.profiles.get(&id) else {
        return Ok(false);
    };
    let cleanup = matches!(action, VfAction::Reset | VfAction::Fault);
    if cleanup {
        if let Some(mut pending) = profile.vf.clone() {
            pending.pending = true;
            persist(store, path, &id, Some(pending), ProfileStatus::Failed)?;
        }
    }
    let profile = &store.profiles[&id];
    if gpu.family != GpuFamily::Tu102
        || profile.family != gpu.family
        || profile.pci_device != gpu.pci_device
        || !gpu.has_stable_identity()
        || gpu.minor.is_none()
        || !gpu.has_board_uuid()
        || profile.uuid != gpu.uuid
    {
        return Ok(false);
    }
    if id != gpu.id && !cleanup && !profile.vf.as_ref().is_some_and(|v| v.pending) {
        return Ok(false);
    }
    let saved = profile.vf.clone();
    let mut caps = backend.vf_limits();
    let calibrating = matches!(action, VfAction::Calibrate { .. });
    if saved.is_none() && (!calibrating || caps == STOCK) {
        return Ok(false);
    }
    if calibrating
        && profile.status != ProfileStatus::Unprofiled
        && action != (VfAction::Calibrate { force: true })
    {
        return Ok(false);
    }
    let recovering = saved.as_ref().is_some_and(|v| v.pending);
    let overrides = backend.manual_overrides();
    if BOOT_OFFSETS
        .iter()
        .any(|key| overrides.is_locked(Some(key), None, &gpu.bdf))
    {
        if recovering || cleanup {
            return Err(io::Error::other(
                "manual VF override blocks pending rollback",
            ));
        }
        return Ok(false);
    }
    if !unique_device(backend, gpu) || (!cleanup && !recovering && backend.is_gpu_busy(gpu)) {
        return Ok(false);
    }
    let Some(dev) = backend.open_vf(gpu) else {
        if cleanup || recovering {
            return Err(io::Error::other("cannot verify pending VF reset"));
        }
        eprintln!(
            "nvdriver-tune: {} VF controls or verified UUID unavailable",
            gpu.bdf
        );
        return Ok(false);
    };
    let dev = dev.as_ref();
    if !cleanup && !recovering {
        for (i, cap) in caps.iter_mut().enumerate() {
            if *cap == 0 {
                continue;
            }
            *cap = match dev.bounds(i) {
                Some((lo, hi)) if lo <= 0 && hi > 0 => {
                    (*cap).min(u16::try_from(hi).unwrap_or(u16::MAX))
                }
                _ => {
                    eprintln!(
                        "nvdriver-tune: {} no programmable VF range for domain {i}",
                        gpu.bdf
                    );
                    0
                }
            };
        }
    }
    if let Some(ref vf) = saved {
        if vf.vbios != dev.vbios() {
            if action == VfAction::Reset
                && (0..2).all(|i| vf.mhz[i] == 0 || dev.current(i) == Some(0))
            {
                persist(store, path, &id, None, ProfileStatus::Demoted)?;
                return Ok(true);
            }
            if recovering || cleanup {
                return Err(io::Error::other(
                    "cannot verify pending VF rollback across a VBIOS change",
                ));
            }
            eprintln!(
                "nvdriver-tune: {} VBIOS changed; reset the old profile",
                gpu.bdf
            );
            return Ok(false);
        }
        if cleanup || recovering || calibrating || (0..2).any(|i| vf.mhz[i] > caps[i]) {
            if !cleanup && !recovering {
                persist(
                    store,
                    path,
                    &id,
                    Some(VfProfile {
                        pending: true,
                        ..vf.clone()
                    }),
                    ProfileStatus::Failed,
                )?;
            }
            if recovering && !cleanup {
                // A previous rename may have failed directory sync.
                store.save_atomic(path)?;
            }
            // Under exclusive control the journal covers a setter interrupted
            // before confirmation. restore still refuses a different live value.
            restore(dev, vf.mhz)?;
            let status = if cleanup || recovering {
                ProfileStatus::Demoted
            } else {
                ProfileStatus::Unprofiled
            };
            let current = (action == VfAction::Fault || (!cleanup && recovering)).then_some(gpu);
            persist_profiles(store, path, &id, None, status, current)?;
            if !calibrating || recovering {
                return Ok(!calibrating);
            }
        }
    }
    if caps == STOCK {
        return Ok(false);
    }
    let mut baseline = [(0, 0.0); 2];
    if action == VfAction::Apply {
        let Some(vf) = saved else {
            return Ok(false);
        };
        let mut missing = false;
        for (i, target) in vf.mhz.into_iter().enumerate() {
            if target == 0 {
                continue;
            }
            match readback(dev, i)? {
                0 => missing = true,
                v if v == i32::from(target) => {}
                _ => return Ok(false),
            }
        }
        if !missing {
            return Ok(false);
        }
        caps = vf.mhz;
    } else {
        for (i, domain) in DOMAINS.into_iter().enumerate() {
            if caps[i] == 0 {
                continue;
            }
            if check_pair(dev, STOCK).is_err() {
                return Ok(false);
            }
            baseline[i] = match measure(backend, gpu, domain) {
                Ok(Some(sample)) => sample,
                Ok(None) => return Ok(false),
                Err(e) => {
                    persist(store, path, &gpu.id, None, ProfileStatus::Failed)?;
                    return Err(e);
                }
            };
        }
    }
    let record = |mhz, pending| {
        Some(VfProfile {
            vbios: dev.vbios().to_owned(),
            mhz,
            pending,
            uncertain: None,
        })
    };
    if calibrating && check_pair(dev, STOCK).is_err() {
        return Ok(false);
    }
    let mut best = caps;
    if calibrating {
        best = STOCK;
        let mut best_score = 0.0;
        for candidate in [caps.map(|n| n / 2), caps] {
            if candidate == STOCK {
                continue;
            }
            let mut attempted = STOCK;
            let result = raise(backend, gpu, dev, candidate, store, path, &mut attempted)
                .and_then(|raised| {
                    if raised {
                        verify_pair(backend, gpu, dev, candidate, &baseline)
                    } else {
                        Ok(None)
                    }
                });
            restore(dev, attempted)?;
            match result {
                Ok(Some(score)) if score > best_score => {
                    best = candidate;
                    best_score = score;
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    persist(store, path, &gpu.id, None, ProfileStatus::Unprofiled)?;
                    return Ok(false);
                }
                Err(e) => {
                    persist(store, path, &gpu.id, None, ProfileStatus::Failed)?;
                    return Err(e);
                }
            }
        }
        if best == STOCK {
            persist(store, path, &gpu.id, None, ProfileStatus::Failed)?;
            eprintln!(
                "nvdriver-tune: {} no verified improvement; retaining stock",
                gpu.bdf
            );
            return Ok(false);
        }
    }
    if !calibrating {
        persist(store, path, &gpu.id, record(best, true), ProfileStatus::Failed)?;
        restore(dev, best)?;
    }
    let mut attempted = STOCK;
    let commit = raise(backend, gpu, dev, best, store, path, &mut attempted).and_then(|raised| {
        if !raised {
            return Ok(false);
        }
        check_pair(dev, best)?;
        if backend.vf_fault(gpu) {
            return Err(io::Error::other("attributed fault during VF qualification"));
        }
        persist(
            store,
            path,
            &gpu.id,
            record(best, false),
            ProfileStatus::Calibrated,
        )?;
        Ok(true)
    });
    if matches!(commit, Ok(false)) {
        restore(dev, attempted)?;
        if calibrating {
            persist(store, path, &gpu.id, None, ProfileStatus::Unprofiled)?;
        } else {
            persist(store, path, &gpu.id, record(best, false), ProfileStatus::Calibrated)?;
        }
        return Ok(false);
    }
    if let Err(e) = commit {
        // A post-rename sync error leaves the calibrated pair visible. Only
        // undo writes when the pending journal is still authoritative.
        if store.profiles[&id]
            .vf
            .as_ref()
            .is_some_and(|v| !v.pending)
        {
            return Err(e);
        }
        restore(dev, attempted)?;
        persist(store, path, &gpu.id, None, ProfileStatus::Failed)?;
        return Err(e);
    }
    eprintln!(
        "nvdriver-tune: {} verified VF offsets: core +{}, memory +{} MHz",
        gpu.bdf, best[0], best[1]
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_invalid_or_disabled_ceiling_never_authorizes_a_raise() {
        assert_eq!(limits_from("", |_| None), STOCK);
        let conf = "NVDRIVER_TU102_CORE_MAX_MHZ=12\nNVDRIVER_TU102_MEM_MAX_MHZ=60\n";
        assert_eq!(limits_from(conf, |_| None), [12, 60]);
        assert_eq!(
            limits_from(conf, |k| k.contains("CORE").then(|| "0".into())),
            [0, 60]
        );
        for bad in ["-1", "1.5", "65536", "", "unknown"] {
            assert_eq!(limits_from(conf, |_| Some(bad.into())), STOCK);
        }
    }
}
