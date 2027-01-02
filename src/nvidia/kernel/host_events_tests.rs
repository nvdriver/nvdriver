use super::*;
use crate::irq::INTX;

unsafe extern "C" {
    fn fixture_gp102_engine_events_set(rc: i32);
    fn fixture_gp102_engine_events_counts(posts: *mut u32, last_mask: *mut u32, later: *mut u32);
}

/// The words of an entry that [`take_pending`] uses, with events on.
struct Word {
    gpu: AtomicU32,
    on: AtomicBool,
    pending: AtomicU32,
    generation: AtomicU32,
}

impl Word {
    fn new(gpu: u32, pending: u32) -> Self {
        Self {
            gpu: AtomicU32::new(gpu),
            on: AtomicBool::new(true),
            pending: AtomicU32::new(pending),
            generation: AtomicU32::new(1),
        }
    }
    fn take_hooked(&self, a: impl FnOnce(), b: impl FnOnce(), c: impl FnOnce()) -> Option<(u32, u32)> {
        take_pending(&self.gpu, &self.on, &self.pending, &self.generation, a, b, c)
    }
    fn take_with(&self, between: impl FnOnce()) -> Option<(u32, u32)> {
        self.take_hooked(between, || {}, || {})
    }
    fn take(&self) -> Option<(u32, u32)> {
        take_pending_locked(&self.gpu, &self.on, &self.pending, &self.generation).map(|(gpu, p, _)| (gpu, p))
    }
}

/// A paused-owner restore and an owner close are serialized by `EventsLock`: the close
/// waits for the restore window to end, then clears the slot, so the restored word can
/// never land after the close and survive into a later bind of the same slot.
///
/// Contention is confirmed on the closer's actual acquisition path: the host fixture
/// records a failed `trylock` of `EventsLock` before blocking, and the test waits for that
/// count to rise before checking that close has not completed. The closer cannot be
/// descheduled after "starting" and pass the test without reaching the lock.
#[test]
fn restore_is_serialized_with_owner_close() {
    unsafe extern "C" {
        fn fixture_host_events_lock_waits() -> usize;
    }
    // SAFETY: host kernel-unit fixture counter, read-only and serialized per test process.
    let waits_base = unsafe { fixture_host_events_lock_waits() };
    let owner = 0x3000usize as *mut c_void;
    let pci = 0x2000usize as *mut c_void;
    let idx = ENTRIES
        .iter()
        .position(|e| e.pci.load(Ordering::Acquire).is_null())
        .expect("free entry");
    let e = &ENTRIES[idx];
    {
        let _lock = EventsLock::acquire();
        let m = &ENTRIES[idx];
        m.pci.store(pci, Ordering::Release);
        m.owner.store(owner, Ordering::Release);
        m.gpu.store(7, Ordering::Release);
        m.on.store(true, Ordering::Release);
        m.pending.store(0x5, Ordering::Release);
        m.generation.store(1, Ordering::Release);
    }
    let paused = AtomicBool::new(false);
    let proceed = AtomicBool::new(false);
    let close_done = AtomicBool::new(false);
    let owner_addr = owner as usize;
    let got = std::thread::scope(|scope| {
        let consumer = scope.spawn(|| {
            let e = &ENTRIES[idx];
            let _lock = EventsLock::acquire();
            take_pending(
                &e.gpu,
                &e.on,
                &e.pending,
                &e.generation,
                || {
                    // Owner masks between the generation check and the `on` check.
                    e.on.store(false, Ordering::Release);
                },
                || {
                    // Pause between the `on` check and the paused-owner restore.
                    paused.store(true, Ordering::Release);
                    while !proceed.load(Ordering::Acquire) {
                        core::hint::spin_loop();
                    }
                },
                || {},
            )
        });
        while !paused.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let close_done = &close_done;
        let closer = scope.spawn(move || {
            owner_closed(owner_addr as *mut c_void);
            close_done.store(true, Ordering::Release);
        });
        // Wait until the closer's own acquisition path reports contention (its `trylock`
        // failed because the consumer holds `EventsLock`), or it finished without ever
        // contending (a regression: no wait recorded).
        let mut saw_wait = false;
        while !saw_wait && !close_done.load(Ordering::Acquire) {
            // SAFETY: read-only host fixture counter.
            saw_wait = unsafe { fixture_host_events_lock_waits() } > waits_base;
            if !saw_wait {
                core::hint::spin_loop();
            }
        }
        let closed_early = close_done.load(Ordering::Acquire);
        proceed.store(true, Ordering::Release);
        let got = consumer.join().unwrap();
        closer.join().unwrap();
        (saw_wait, closed_early, got)
    });
    let (saw_wait, closed_early, got) = got;
    assert!(
        saw_wait,
        "the closer must reach EventsLock and wait on it before the restore window ends"
    );
    assert!(
        !closed_early,
        "owner close must wait for the paused restore window"
    );
    assert_eq!(got, None);
    assert!(close_done.load(Ordering::Acquire));
    assert!(e.pci.load(Ordering::Acquire).is_null());
    assert!(e.owner().is_null());
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "a restore that began before owner close is cleared by it; no stale word survives for slot reuse"
    );
}

/// The deferred retry accounts a post only to the activation the pending word was
/// taken from: an owner close or a slot rebind during `post_now` resets `posts` and releases
/// the slot, and the post made for the old activation must not land on the freed or
/// rebound entry.
#[test]
fn retry_post_counter_is_attributed_to_captured_activation() {
    let owner = 0x3100usize as *mut c_void;
    let pci = 0x2100usize as *mut c_void;
    let idx = ENTRIES
        .iter()
        .position(|e| e.pci.load(Ordering::Acquire).is_null())
        .expect("free entry");
    let setup = |pending: u32, generation: u32| {
        let _lock = EventsLock::acquire();
        let m = &ENTRIES[idx];
        m.pci.store(pci, Ordering::Release);
        m.owner.store(owner, Ordering::Release);
        m.gpu.store(7, Ordering::Release);
        m.on.store(true, Ordering::Release);
        m.pending.store(pending, Ordering::Release);
        m.generation.store(generation, Ordering::Release);
        m.posts.store(0, Ordering::Release);
    };
    // 1. Unchanged activation: the post is counted.
    setup(0x5, 1);
    let mut posted = Vec::new();
    retry(&mut |gpu, p| posted.push((gpu, p)));
    assert!(posted.contains(&(7, 0x5)), "posted: {posted:?}");
    let e = &ENTRIES[idx];
    assert_eq!(e.posts.load(Ordering::Acquire), 1);

    // 2. Owner close during `post_now`: the reset entry does not get the old activation's post.
    setup(0x6, 2);
    let mut posted = Vec::new();
    retry(&mut |gpu, p| {
            posted.push((gpu, p));
            owner_closed(owner);
        });
    assert_eq!(posted, [(7, 0x6)]);
    assert_eq!(e.posts.load(Ordering::Acquire), 0);
    assert!(e.pci.load(Ordering::Acquire).is_null());

    // 3. Slot rebound to a new activation during `post_now`: the generation changed, so the
    //    old activation's post is not counted for the new one.
    setup(0x7, 3);
    let mut posted = Vec::new();
    retry(&mut |gpu, p| {
            posted.push((gpu, p));
            owner_closed(owner);
            let _lock = EventsLock::acquire();
            let m = &ENTRIES[idx];
            m.pci.store(pci, Ordering::Release);
            m.owner.store(owner, Ordering::Release);
            m.gpu.store(9, Ordering::Release);
            m.on.store(true, Ordering::Release);
            m.pending.store(0x8, Ordering::Release);
            m.generation.store(5, Ordering::Release);
            m.posts.store(0, Ordering::Release);
        });
    assert_eq!(posted, [(7, 0x7)]);
    assert_eq!(
        e.posts.load(Ordering::Acquire),
        0,
        "old post must not be counted into the rebound activation"
    );
    assert_eq!(e.pending.load(Ordering::Acquire), 0x8);
    // Clean up the slot: close the owner.
    owner_closed(owner);
    assert!(e.pci.load(Ordering::Acquire).is_null());
}

/// `chain` and `alone` must call `nv_rs_irq_bind` (which takes the sleepable
/// IRQ transition mutex) with `EventsLock` released: both the normal path and the fallback
/// when the table has no free slot.
#[test]
fn bind_is_called_with_events_lock_released() {
    unsafe extern "C" {
        fn fixture_irq_regs(
            model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
        );
        fn fixture_host_events_lock_bind_reset();
        fn fixture_host_events_lock_bind_counts(
            free_count: *mut usize,
            held_count: *mut usize,
        );
    }
    unsafe extern "C" fn t_mask(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn t_unmask(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn t_top(_: *mut c_void, _: u32) -> u32 {
        0
    }
    unsafe extern "C" fn t_thread(_: *mut c_void, _: u32) {}
    static TEST_OPS: IrqCallbacks = IrqCallbacks {
        mask: t_mask,
        unmask: t_unmask,
        top: t_top,
        thread: t_thread,
    };
    unsafe extern "C" fn regs(_: *mut c_void, _: u64, v: *mut u32, write: bool) -> i32 {
        if !write {
            // SAFETY: the fixture passes a valid word.
            unsafe { *v = 1 };
        }
        0
    }
    let counts = || {
        let (mut free, mut held) = (0usize, 0usize);
        // SAFETY: host test fixture counters.
        unsafe {
            fixture_host_events_lock_bind_counts(&mut free, &mut held);
        }
        (free, held)
    };
    /// Clears the register model and the table slots on drop, including on an assertion
    /// failure, so one failing case cannot leave events enabled for the next test.
    struct BindFixtureGuard(*mut c_void);
    impl Drop for BindFixtureGuard {
        fn drop(&mut self) {
            owner_closed(self.0);
            // SAFETY: reverses the `fixture_irq_regs(Some(regs))` of the test.
            unsafe { fixture_irq_regs(None) };
        }
    }
    let owner = 0x4100usize as *mut c_void;
    let pci = 0x2100usize as *mut c_void;
    // SAFETY: test setup; the guard clears the model and the table on return.
    unsafe { fixture_irq_regs(Some(regs)) };
    let _guard = BindFixtureGuard(owner);
    // SAFETY: host test fixture reset.
    unsafe { fixture_host_events_lock_bind_reset() };
    // SAFETY: the fixture stands for the owner, and the callbacks are static.
    let rc = unsafe { chain(&GV100, owner, pci, 7, &TEST_OPS, core::ptr::null_mut(), true) };
    assert_eq!(rc, 0);
    assert_eq!(counts(), (1, 0), "normal chain bind must run outside EventsLock");
    owner_closed(owner);
    // SAFETY: host test fixture reset.
    unsafe { fixture_host_events_lock_bind_reset() };
    // SAFETY: the fixture stands for the owner, and the callbacks are static.
    let _rc = unsafe { alone(&GV100, owner, pci, 7) };
    let (free, held) = counts();
    assert!(free >= 1, "alone bind must run outside EventsLock");
    assert_eq!(held, 0, "alone bind must not run under EventsLock");
    // A second GPU has an entry of its own, and the close of one owner leaves the other.
    let (owner2, pci2) = (0x4200usize as *mut c_void, 0x2200usize as *mut c_void);
    unsafe extern "C" { fn fixture_gp102_events_set(mask: u32); }
    // SAFETY: as above; the parameter turns the events of a GP102 on.
    let rc = unsafe {
        fixture_gp102_events_set(1);
        chain(&GP102, owner2, pci2, 8, &TEST_OPS, core::ptr::null_mut(), true)
    };
    assert_eq!((rc, entries()), (0, 2));
    owner_closed(owner);
    assert_eq!(entries(), 1);
    // SAFETY: the default of the fixture.
    unsafe { fixture_gp102_events_set(0) };
    owner_closed(owner2);
    assert_eq!(entries(), 0);
    // Saturate the table: the fallback bind must also run outside the lock.
    {
        let _lock = EventsLock::acquire();
        for (i, e) in ENTRIES.iter().enumerate() {
            e.pci.store((0x5000 + i) as *mut c_void, Ordering::Release);
            e.owner.store(owner, Ordering::Release);
            e.gpu.store(u32::try_from(i).unwrap() + 1, Ordering::Release);
        }
    }
    // SAFETY: host test fixture reset.
    unsafe { fixture_host_events_lock_bind_reset() };
    // SAFETY: the fixture stands for the owner, and the callbacks are static.
    let rc = unsafe { chain(&GV100, owner, pci, 7, &TEST_OPS, core::ptr::null_mut(), true) };
    assert_eq!(rc, 0);
    assert_eq!(
        counts(),
        (1, 0),
        "saturated table fallback bind must run outside EventsLock"
    );
    // SAFETY: host test fixture reset; the saturated slots stay until the guard clears them.
    unsafe { fixture_host_events_lock_bind_reset() };
    // SAFETY: the fixture stands for the owner, and the callbacks are static.
    let rc = unsafe { alone(&GV100, owner, pci, 7) };
    assert_eq!(rc, None, "a full table leaves the events off");
    assert_eq!(
        counts(),
        (0, 0),
        "a saturated table leaves alone bind without nv_rs_irq_bind"
    );
}

/// A generation change between the generation load and the swap
/// (a stop/start or owner close inside the window) discards the combined word instead of
/// restoring it into the new activation; a stable generation still delivers its word.
#[test]
fn take_pending_drops_word_across_generation_change() {
    let e = Word::new(7, 0x3);
    assert_eq!(
        e.take(),
        Some((7, 0x3))
    );
    assert_eq!(e.pending.load(Ordering::Acquire), 0);

    // Events off: no word is handed to post and the paused owner keeps it.
    e.on.store(false, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    assert_eq!(
        e.take(),
        None
    );
    assert_eq!(e.pending.load(Ordering::Acquire), 0x5);

    // The same activation resumes: its word is delivered to its GPU.
    e.on.store(true, Ordering::Release);
    assert_eq!(
        e.take(),
        Some((7, 0x5))
    );

    // The generation changes between the generation load and the swap with a combined
    // old/new word in `pending` (old 0x5 | new 0x8): the swap takes it and the snapshot
    // drops it, never restoring it into the new activation.
    e.pending.store(0x5, Ordering::Release);
    let got = e.take_with(|| {
            e.generation.fetch_add(1, Ordering::AcqRel);
            e.gpu.store(11, Ordering::Release);
            e.pending.fetch_or(0x8, Ordering::AcqRel);
            e.on.store(false, Ordering::Release);
            e.generation.fetch_add(1, Ordering::AcqRel);
            e.on.store(true, Ordering::Release);
    });
    assert_eq!(got, None);
    assert_eq!(e.pending.load(Ordering::Acquire), 0);

    // A new activation's own word is posted to the new GPU.
    e.pending.store(0x6, Ordering::Release);
    assert_eq!(
        e.take(),
        Some((11, 0x6))
    );
}

/// A paused-owner restore that lands after a concurrent unmask stored `on` and read `pending`
/// as 0 must schedule the deferred pass itself, so the restored word is not lost until the
/// next interrupt; the generation checks still drop a word whose activation changed.
#[test]
fn restore_schedules_deferred_pass_when_owner_resumes_meanwhile() {
    let e = Word::new(0, 0);
    e.gpu.store(7, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.generation.store(1, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    // SAFETY: host test fixture counters are reset for this test's later-call check.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = e.take_hooked(
        || {
            // Owner masks between the generation load and the swap.
            e.on.store(false, Ordering::Release);
        },
        || {},
        || {
            // Unmask resumes after its own `pending` read: it only stores `on`.
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None, "the paused owner keeps the word");
    assert_eq!(e.pending.load(Ordering::Acquire), 0x5);
    let (mut posts, mut last_mask, mut later) = (0u32, 0u32, 0u32);
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 1, "resumed owner must get a deferred pass for the restored word");
    assert_eq!(posts, 0, "the restore itself must not post");
    // The deferred pass takes the restored word for the same activation.
    assert_eq!(
        e.take(),
        Some((7, 0x5))
    );
    // Same activation: the paused-owner restore keeps the new word even when the owner
    // resumed in the restore hook, and schedules one more deferred pass for it.
    e.pending.store(0x9, Ordering::Release);
    // SAFETY: host test fixture configuration.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = e.take_hooked(
        || {
            e.on.store(false, Ordering::Release);
        },
        || {},
        || {
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None);
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x9,
        "same activation keeps the word"
    );
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 1, "one more deferred pass for the resumed owner");
    assert_eq!(posts, 0, "the restore itself still does not post");
    assert_eq!(
        e.take(),
        Some((7, 0x9)),
        "the deferred pass takes the restored word for the same activation"
    );
    // A generation change in the restore window drops the word instead of restoring the
    // old activation's pending bits into the new one, and schedules no deferred pass.
    e.pending.store(0xb, Ordering::Release);
    // SAFETY: host test fixture configuration.
    unsafe {
        fixture_gp102_engine_events_set(0);
    }
    let got = e.take_hooked(
        || {
            e.on.store(false, Ordering::Release);
        },
        || {
            e.generation.fetch_add(1, Ordering::AcqRel);
        },
        || {
            e.on.store(true, Ordering::Release);
        },
    );
    assert_eq!(got, None, "an old activation's word is dropped");
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "a word swapped before the generation change is not restored"
    );
    // SAFETY: host test fixture query.
    unsafe {
        fixture_gp102_engine_events_counts(&mut posts, &mut last_mask, &mut later);
    }
    assert_eq!(later, 0, "no deferred pass for a dropped word");
    assert_eq!(posts, 0, "no post for a dropped word");
}

#[test]
fn take_pending_rejects_slot_reused_between_load_and_swap() {
    let e = Word::new(0, 0);
    assert_eq!(e.gpu.load(Ordering::Acquire), 0);
    e.on.store(true, Ordering::Release);

    // The deferred snapshot loads the fresh slot's generation; `start` then claims/reuses
    // the slot, stores the GPU, and the IRQ sets a pending word before the swap. The word
    // belongs to the new activation and the old snapshot must neither post it nor restore it.
    let got = e.take_with(|| {
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(9, Ordering::Release);
        e.pending.fetch_or(0x5, Ordering::AcqRel);
    });
    assert_eq!(
        got, None,
        "a reused slot must not pair the new pending word with GPU 0"
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "the old snapshot drops the mixed word instead of restoring it into the new activation"
    );

    // With the generation stable, the snapshot returns the slot's own GPU and word.
    e.pending.store(0x7, Ordering::Release);
    assert_eq!(
        e.take(),
        Some((9, 0x7))
    );

    // A stop between the generation load and the swap bumps the generation and clears
    // `on`; the swapped word is dropped and never restored.
    e.pending.store(0x9, Ordering::Release);
    let got = e.take_with(|| {
        e.on.store(false, Ordering::Release);
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(0, Ordering::Release);
    });
    assert_eq!(got, None);
    assert_eq!(e.pending.load(Ordering::Acquire), 0);

    // A complete stop/start between the generation load and the swap: a word set by the
    // new activation is taken by the swap and must be discarded, not posted for the old one
    // and not restored into the new activation (a later deferred post would read the new GPU).
    e.gpu.store(9, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.pending.store(0x3, Ordering::Release);
    let got = e.take_with(|| {
        e.on.store(false, Ordering::Release);
        e.generation.fetch_add(1, Ordering::AcqRel);
        e.gpu.store(11, Ordering::Release);
        e.pending.store(0x5, Ordering::Release);
        e.on.store(true, Ordering::Release);
    });
    assert_eq!(got, None);
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0,
        "no post and no restore for a word whose activation changed"
    );
    // The new activation's own next word is still delivered to its GPU.
    e.pending.store(0x6, Ordering::Release);
    assert_eq!(
        e.take(),
        Some((11, 0x6))
    );

    // A pause (generation stable, `on` false) keeps the word: the same activation resumes
    // and posts it later.
    e.gpu.store(9, Ordering::Release);
    e.on.store(true, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    assert_eq!(
        e.take_with(|| {
            e.on.store(false, Ordering::Release);
        }),
        None
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x5,
        "a paused owner keeps its pending word"
    );
    assert_eq!(
        e.take(),
        None
    );
    assert_eq!(
        e.pending.load(Ordering::Acquire),
        0x5,
        "a paused slot does not consume its word"
    );
    // A new activation (generation changed, `on` true) does not restore the old word.
    e.on.store(true, Ordering::Release);
    e.pending.store(0x5, Ordering::Release);
    assert_eq!(
        e.take_with(|| {
            e.generation.fetch_add(1, Ordering::AcqRel);
        }),
        None
    );
    assert_eq!(e.pending.load(Ordering::Acquire), 0);
}

    #[test]
    fn gp104_p4_top_mask_unmask_and_close() {
        use nv_rs_core::gpu::timeout::GpuId;
        use nv_rs_core::mmu::{
            engine_cache::EngineCache,
            engine_discovery::{Profile, Topology},
        };
        unsafe extern "C" {
            fn fixture_irq_regs(
                model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
            );
            fn fixture_set_irq_bind_busy_no_mask(enable: i32);
            fn fixture_set_irq_mode(mode: u32);
            fn fixture_irq_top() -> u32;
            fn nv_rs_irq_close_notify(owner: *mut c_void, retire: extern "C" fn(*mut c_void)) -> i32;
            fn nv_rs_test_fast_nonstall_reset();
        }
        static MODE: AtomicU32 = AtomicU32::new(0);
        static PMC_READS: AtomicU32 = AtomicU32::new(0);
        static GR_ACK: AtomicU32 = AtomicU32::new(0);
        static CLEAR_WRITES: AtomicU32 = AtomicU32::new(0);
        static REARM_BEFORE_SET: AtomicU32 = AtomicU32::new(0);
        static SET_WRITES: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn regs(_: *mut c_void, off: u64, v: *mut u32, write: bool) -> i32 {
            let mode = MODE.load(Ordering::Acquire);
            if mode == 2 {
                return -19;
            }
            if write {
                if mode == 6 && off == u64::from(MSI_REARM) {
                    return -19;
                }
                // SAFETY: the fixture supplies the register value for each write.
                let value = unsafe { *v };
                if off == 0x40_0120 {
                    GR_ACK.store(value, Ordering::Release);
                } else if off == u64::from(MSI_REARM) {
                    REARM_BEFORE_SET.store(if value == 0 { 1 } else { 3 }, Ordering::Release);
                } else if off == u64::from(PMC_INTR_EN_SET_NONSTALL) {
                    if REARM_BEFORE_SET.load(Ordering::Acquire) == 1 {
                        REARM_BEFORE_SET.store(2, Ordering::Release);
                    }
                    SET_WRITES.fetch_add(1, Ordering::Relaxed);
                } else if off == 0x184 {
                    CLEAR_WRITES.fetch_add(1, Ordering::Relaxed);
                }
                return 0;
            }
            // SAFETY: fixture passes a valid output word pointer.
            unsafe {
                *v = match (mode, off) {
                    (5, 0x104) => {
                        if PMC_READS.fetch_add(1, Ordering::Relaxed) == 0 {
                            1 << 12
                        } else {
                            u32::MAX
                        }
                    }
                    (4, 0x104 | 0x144) => u32::MAX,
                    (1, 0x144) => 1,
                    (0, 0x104) => 1 << 12,
                    (0, 0x40_0120) => 2,
                    _ => 0,
                };
            }
            0
        }
        let (mut device_words, mut runlist_masks) = ([0u32; 64], [0u32; 16]);
        (device_words[0], device_words[1], device_words[2]) = (
            0x8000_003e | (1 << 21) | (12 << 15),
            0x8000_0003,
            5 | (0x10 << 3),
        );
        runlist_masks[0] = 1 << 1;
        let topo = Topology {
            pbdma_count: 1,
            fault_id_base: 0,
            runlist_masks,
            device_words,
            skip_unknown_devices: false,
        };
        let mut cache = EngineCache::<8>::new(GpuId(42)).unwrap();
        let owner_id = cache.adopt(GpuId(42)).unwrap();
        cache.construct_for(owner_id, &topo, Profile::Gp104).unwrap();
        let sources = gp104_nonstall::Sources::from_fifo(&cache.published(owner_id).unwrap()).unwrap();
        let (owner, pci) = (0x5100usize as *mut c_void, 0x5200usize as *mut c_void);
        struct Guard(*mut c_void);
        impl Drop for Guard {
            fn drop(&mut self) {
                MODE.store(0, Ordering::Release);
                owner_closed(self.0);
                // SAFETY: host test fixture reset.
                unsafe {
                    fixture_set_irq_mode(MSI);
                    fixture_set_irq_bind_busy_no_mask(0);
                    fixture_irq_regs(None);
                    nv_rs_test_fast_nonstall_reset();
                }
            }
        }
        let _guard = Guard(owner);
        MODE.store(0, Ordering::Release);
        // SAFETY: the host fixture owns the shared event-post model for this test.
        unsafe { nv_rs_test_fast_nonstall_reset() };
        // SAFETY: host test fixture registers a valid static register model and owner/pci tokens.
        unsafe {
            fixture_irq_regs(Some(regs));
            assert_eq!(alone_gp104(owner, pci, 42, &sources), 0);
            assert_eq!(alone_gp104(owner, pci, 42, &sources), EINVAL);
            assert_eq!(alone(&GV100, owner, pci, 42), None);
        }
        let e = ENTRIES
            .iter()
            .find(|e| e.pci.load(Ordering::Acquire) == pci)
            .expect("bound P4 slot");
        assert!(e.p4.get().is_some());
        GR_ACK.store(0, Ordering::Release);
        REARM_BEFORE_SET.store(0, Ordering::Release);
        // SAFETY: the fixture holds the registered callback until close.
        unsafe {
            assert_eq!(fixture_irq_top(), WAKE_THREAD);
            assert_eq!(GR_ACK.load(Ordering::Acquire), 2);
            assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 1);
            fixture_set_irq_mode(INTX);
            GR_ACK.store(0, Ordering::Release);
            REARM_BEFORE_SET.store(0, Ordering::Release);
            assert_eq!(fixture_irq_top(), WAKE_THREAD);
            assert_eq!(GR_ACK.load(Ordering::Acquire), 2);
            assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 0);
            fixture_set_irq_mode(MSI);
        }
        assert_ne!(e.pending.load(Ordering::Acquire) & 1, 0);
        assert_eq!(
            translate_p4_events((1 << 0) | (1 << 11) | (1 << 12) | (1 << 13) | (1 << 14) | (1 << 15)),
            (1 << 0)
                | (1 << SLOT_FIFO)
                | (1 << SLOT_NVENC0)
                | (1 << (SLOT_NVENC0 + 1))
                | (1 << SLOT_SEC2)
                | (1 << SLOT_NVDEC0)
        );
        e.pending.store(0, Ordering::Release);
        PMC_READS.store(0, Ordering::Release);
        MODE.store(5, Ordering::Release);
        // SAFETY: the fixture holds the registered callback until close.
        assert_eq!(unsafe { fixture_irq_top() }, NONE);
        assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 1);
        assert_eq!(e.pending.load(Ordering::Acquire), 0);
        MODE.store(3, Ordering::Release);
        assert_eq!(e.top_p4(), (false, false));
        MODE.store(4, Ordering::Release);
        assert_eq!(e.top_p4(), (false, false));
        assert_eq!(e.mask_p4_hw(), ESTALE);
        MODE.store(0, Ordering::Release);
        REARM_BEFORE_SET.store(0, Ordering::Release);
        SET_WRITES.store(0, Ordering::Release);
        assert_eq!(e.unmask_p4_hw(), 0);
        assert_eq!(REARM_BEFORE_SET.load(Ordering::Acquire), 2);
        assert_eq!(SET_WRITES.load(Ordering::Acquire), 1);
        assert!(e.on.load(Ordering::Acquire));
        MODE.store(6, Ordering::Release);
        SET_WRITES.store(0, Ordering::Release);
        assert_eq!(e.unmask_p4_hw(), -19);
        assert_eq!(SET_WRITES.load(Ordering::Acquire), 0);
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(0, Ordering::Release);
        assert_eq!(e.unmask_p4_hw(), 0);
        assert!(e.on.load(Ordering::Acquire));
        MODE.store(1, Ordering::Release);
        assert_eq!(e.mask_p4_hw(), ESTALE);
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(2, Ordering::Release);
        assert_eq!((e.top_p4(), e.mask_p4_hw(), e.unmask_p4_hw()), ((false, false), ESTALE, ENODEV));
        assert!(!e.on.load(Ordering::Acquire));
        MODE.store(0, Ordering::Release);
        assert_eq!(e.mask_p4_hw(), 0);
        assert_eq!(e.unmask_p4_hw(), 0);
        assert!(e.on.load(Ordering::Acquire));
        extern "C" fn retire(owner: *mut c_void) {
            owner_closed(owner);
        }
        // SAFETY: the fixture holds the live owner and registered callbacks.
        assert_eq!(unsafe { nv_rs_irq_close_notify(owner, retire) }, 0);
        assert!(e.p4.get().is_none() && e.pci.load(Ordering::Acquire).is_null());
        // Incumbent-owner -EBUSY (ops->mask not invoked) must not touch hardware or retain slot.
        CLEAR_WRITES.store(0, Ordering::Release);
        // SAFETY: fixture register model is active with live tokens.
        unsafe {
            fixture_set_irq_bind_busy_no_mask(1);
            assert_eq!(alone_gp104(owner, pci, 42, &sources), -16);
        }
        assert_eq!(CLEAR_WRITES.load(Ordering::Acquire), 0);
        assert!(
            e.p4.get().is_none()
                && !e.p4_mask_dirty.load(Ordering::Acquire)
                && !e.p4_mask_attempted.load(Ordering::Acquire)
                && e.pci.load(Ordering::Acquire).is_null()
                && e.owner().is_null()
        );
        MODE.store(1, Ordering::Release);
        // SAFETY: the fixture owns the callback and tokens through the successful close.
        unsafe {
            assert_eq!(alone_gp104(owner, pci, 42, &sources), ESTALE);
            assert_eq!(CLEAR_WRITES.load(Ordering::Acquire), 2);
            assert_eq!(nv_rs_irq_close_notify(owner, retire), -5);
            assert!(e.p4.get().is_some() && e.p4_mask_dirty.load(Ordering::Acquire));
            MODE.store(0, Ordering::Release);
            assert_eq!(nv_rs_irq_close_notify(owner, retire), 0);
        }
        assert!(e.p4.get().is_none() && !e.p4_mask_dirty.load(Ordering::Acquire));
    }

/// A free table slot of the GP102 chip for a direct call of the top half or the arm: the given non-stall mask, GR bit and CE0
/// bit (`u32::MAX`: none), nothing stuck or pending.
fn top_slot(owner: usize, pci: usize, mask: u32, gr_bit: u32, ce0: u32) -> &'static HostEvents {
    let _lock = EventsLock::acquire();
    let e = ENTRIES
        .iter()
        .find(|e| e.pci.load(Ordering::Acquire).is_null())
        .expect("free entry");
    e.gr_ack.store(GP102.gr_ack, Ordering::Release);
    e.pci.store(pci as *mut c_void, Ordering::Release);
    e.owner.store(owner as *mut c_void, Ordering::Release);
    e.gpu.store(7, Ordering::Release);
    e.mask.store(mask, Ordering::Release);
    e.gr_bit.store(gr_bit, Ordering::Release);
    e.ce_bit[0].store(ce0, Ordering::Release);
    e.inner_is_live_irq.store(false, Ordering::Release);
    e
}

/// Without a stall handler (`live_pci_irq=0`), an MSI that finds nothing pending is re-armed, else the GPU sends no other
/// one. A status that cannot be read, or an enabled stall interrupt of something else, is not.
#[test]
fn a_standalone_interrupt_with_nothing_pending_is_rearmed() {
    unsafe extern "C" {
        fn fixture_irq_regs(
            model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
        );
    }
    static NONSTALL: AtomicU32 = AtomicU32::new(0);
    static STALL: AtomicU32 = AtomicU32::new(0);
    static STALL_EN: AtomicU32 = AtomicU32::new(0);
    static REARMS: AtomicU32 = AtomicU32::new(0);
    static OTHER_WRITES: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn regs(_: *mut c_void, off: u64, v: *mut u32, write: bool) -> i32 {
        if write {
            let count = if off as u32 == MSI_REARM { &REARMS } else { &OTHER_WRITES };
            count.fetch_add(1, Ordering::AcqRel);
            return 0;
        }
        let value = match off as u32 {
            PMC_INTR_NONSTALL => NONSTALL.load(Ordering::Acquire),
            0x100 => STALL.load(Ordering::Acquire),
            0x140 => STALL_EN.load(Ordering::Acquire),
            _ => 0,
        };
        // SAFETY: the fixture passes a valid output word.
        unsafe { *v = value };
        0
    }
    let (owner, pci) = (0x7d00usize as *mut c_void, 0x7e00usize as *mut c_void);
    struct RearmGuard(*mut c_void);
    impl Drop for RearmGuard {
        fn drop(&mut self) {
            owner_closed(self.0);
            // SAFETY: reverses the `fixture_irq_regs(Some(regs))` of the test.
            unsafe { fixture_irq_regs(None) };
        }
    }
    // SAFETY: a static register model, removed by the guard.
    unsafe { fixture_irq_regs(Some(regs)) };
    let e = top_slot(owner as usize, pci as usize, 1 << 12, 12, u32::MAX);
    let _guard = RearmGuard(owner);
    for (name, nonstall, stall, enabled, rearms) in [
        ("nothing pending", 0, 0, 0, 1),
        ("a source that is not ours", 1 << 5, 0, 0, 1),
        ("a stall interrupt that is off", 0, 1 << 24, 0, 1),
        ("a stall interrupt of something else", 0, 1 << 24, 1 << 24, 0),
        ("the status cannot be read", u32::MAX, 0, 0, 0),
        ("the status is a PRI error", 0xbadf_1100, 0, 0, 0),
    ] {
        NONSTALL.store(nonstall, Ordering::Release);
        STALL.store(stall, Ordering::Release);
        STALL_EN.store(enabled, Ordering::Release);
        REARMS.store(0, Ordering::Release);
        // SAFETY: the slot belongs to this test and has no stall handler.
        assert_eq!(unsafe { top(ctx_of(e), 0) }, NONE, "{name}");
        assert_eq!(REARMS.load(Ordering::Acquire), rearms, "{name}");
    }
    assert_eq!(OTHER_WRITES.load(Ordering::Acquire), 0);
}

/// The ordinary arm takes the top half's exclusion (`owner->top_lock`) across the mask snapshot
/// and the enable write, so a stall top half quarantining a pending source in between cannot be
/// re-enabled from the stale snapshot. The interleaving is injected at the arm's MSI re-arm
/// write, which falls between the two: the top half runs under the same lock the adapter's hard
/// IRQ holds around `ops.top`. With the exclusion it waits for the window and quarantines after
/// it, and the source is never left enabled while quarantined; without it the top half runs
/// inside the window and the arm enables a stuck source it reports success for.
#[test]
fn arm_excludes_the_top_half_quarantine_from_the_enable_window() {
    const PGRAPH: u32 = 1 << 12;
    /// The modelled hardware enable word: `PMC_INTR_EN_SET_NONSTALL` sets its bits,
    /// `PMC_INTR_EN_CLEAR_NONSTALL` clears them.
    static HW_EN: AtomicU32 = AtomicU32::new(0);
    static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);
    static QUARANTINE_DONE: AtomicBool = AtomicBool::new(false);
    static QUARANTINED_IN_WINDOW: AtomicBool = AtomicBool::new(false);
    static WINDOW_SIGNALLED: AtomicBool = AtomicBool::new(false);
    /// The top half found the lock held by the arm while the window was open.
    static WAITED_IN_WINDOW: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" {
        fn fixture_irq_top_lock_waits() -> usize;
        fn fixture_irq_regs(
            model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
        );
    }
    unsafe extern "C" fn regs(_: *mut c_void, off: u64, v: *mut u32, write: bool) -> i32 {
        if write {
            // SAFETY: the fixture supplies the register value for each write.
            let val = unsafe { *v };
            match off as u32 {
                PMC_INTR_EN_SET_NONSTALL => {
                    HW_EN.fetch_or(val, Ordering::AcqRel);
                }
                PMC_INTR_EN_CLEAR_NONSTALL => {
                    HW_EN.fetch_and(!val, Ordering::AcqRel);
                }
                MSI_REARM => {
                    // The arm's re-arm write falls between the mask snapshot and the enable
                    // write: the window the top half must be excluded from. Open it here and
                    // keep it open until the top half waits for the lock that the arm holds, or
                    // until it ran because the arm does not hold it. The deadline only ends a
                    // test that fails.
                    if !WINDOW_SIGNALLED.swap(true, Ordering::AcqRel) {
                        // SAFETY: the fixture reads an atomic counter and takes no pointer.
                        let waits = unsafe { fixture_irq_top_lock_waits() };
                        WINDOW_OPEN.store(true, Ordering::Release);
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(30);
                        let mut waited = false;
                        while !waited
                            && !QUARANTINE_DONE.load(Ordering::Acquire)
                            && std::time::Instant::now() < deadline
                        {
                            core::hint::spin_loop();
                            // SAFETY: the fixture reads an atomic counter and takes no pointer.
                            waited = unsafe { fixture_irq_top_lock_waits() } != waits;
                        }
                        WAITED_IN_WINDOW.store(waited, Ordering::Release);
                        QUARANTINED_IN_WINDOW.store(
                            QUARANTINE_DONE.load(Ordering::Acquire),
                            Ordering::Release,
                        );
                    }
                }
                _ => {}
            }
            return 0;
        }
        // SAFETY: the fixture passes a valid output word.
        let out = unsafe { &mut *v };
        *out = match off as u32 {
            PMC_INTR_NONSTALL => PGRAPH,
            // A GR leaf status the top half cannot acknowledge: it quarantines the source.
            0x40_0120 => u32::MAX,
            _ => 0,
        };
        0
    }

    let (owner, pci) = (0x7b00usize as *mut c_void, 0x7c00usize as *mut c_void);
    // SAFETY: a static register model, removed by the guard below.
    unsafe { fixture_irq_regs(Some(regs)) };
    let e = top_slot(owner as usize, pci as usize, PGRAPH, 12, u32::MAX);
    /// Closes the owner of the slot and removes the register model on drop.
    struct ArmGuard(*mut c_void);
    impl Drop for ArmGuard {
        fn drop(&mut self) {
            owner_closed(self.0);
            // SAFETY: reverses the `fixture_irq_regs(Some(regs))` of the test.
            unsafe { fixture_irq_regs(None) };
        }
    }
    let _guard = ArmGuard(owner);
    HW_EN.store(0, Ordering::Release);

    let rc = std::thread::scope(|scope| {
        scope.spawn(move || {
            // The stall top half, as the adapter runs it: under the owner's `top_lock`. Wait
            // for the arm's window to open, then quarantine the pending GR source.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !WINDOW_OPEN.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                core::hint::spin_loop();
            }
            // SAFETY: `e.owner()` is the live owner bound to this slot; the lock is released below.
            let flags = unsafe { nv_rs_irq_top_lock(e.owner()) };
            // SAFETY: `top` runs under the owner's `top_lock` taken above, the exclusion the arm's
            // window holds.
            let _handled = unsafe { top(ctx_of(e), 0) };
            // SAFETY: matches the `nv_rs_irq_top_lock` above on the same owner.
            unsafe { nv_rs_irq_top_unlock(e.owner(), flags) };
            QUARANTINE_DONE.store(true, Ordering::Release);
        });
        // SAFETY: the slot belongs to this test; the arm runs while the top half waits for the
        // window or for the exclusion the arm holds.
        unsafe { unmask_mode(ctx_of(e), true) }
    });

    let (hw_en, stuck, mask, on) = (
        HW_EN.load(Ordering::Acquire),
        e.stuck.load(Ordering::Acquire),
        e.mask.load(Ordering::Acquire),
        e.on.load(Ordering::Acquire),
    );
    assert_eq!(rc, 0, "the arm reports success");
    assert!(
        !QUARANTINED_IN_WINDOW.load(Ordering::Acquire),
        "the stall top half must wait for the arm's enable window: the arm did not hold \
         `owner->top_lock` across the mask snapshot and the enable write"
    );
    assert!(
        WAITED_IN_WINDOW.load(Ordering::Acquire),
        "the stall top half reached the lock while the window was open"
    );
    assert!(
        QUARANTINE_DONE.load(Ordering::Acquire),
        "the injected quarantine ran after the window, so the assertions below cover it"
    );
    assert_eq!(
        hw_en & stuck,
        0,
        "a quarantined source is not left enabled: the top half's clear write masks it"
    );
    assert_ne!(stuck & PGRAPH, 0, "the quarantine took the GR source");
    assert_eq!(mask & PGRAPH, 0, "the GR source is out of the mask");
    assert!(on, "the arm left the non-stall events on");
}

/// A failed stall unmask enables no non-stall source: the adapter does not always call `mask` after it. The masked PFIFO
/// stays in `stuck`, and the next arm that succeeds takes it again.
#[test]
fn a_failed_stall_unmask_enables_nothing_and_keeps_the_pfifo_retry() {
    unsafe extern "C" {
        fn fixture_irq_regs(
            model: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u32, bool) -> i32>,
        );
    }
    static STALL_RC: AtomicU32 = AtomicU32::new(0);
    static WRITES: AtomicU32 = AtomicU32::new(0);
    static ENABLED: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn regs(_: *mut c_void, off: u64, v: *mut u32, write: bool) -> i32 {
        // SAFETY: the fixture passes a valid word.
        let v = unsafe { &mut *v };
        if !write {
            *v = 0;
            return 0;
        }
        WRITES.fetch_add(1, Ordering::AcqRel);
        if off as u32 == PMC_INTR_EN_SET_NONSTALL {
            ENABLED.fetch_or(*v, Ordering::AcqRel);
        }
        0
    }
    unsafe extern "C" fn stall_unmask(_: *mut c_void) -> i32 {
        STALL_RC.load(Ordering::Acquire) as i32
    }
    unsafe extern "C" fn stall_ok(_: *mut c_void) -> i32 {
        0
    }
    unsafe extern "C" fn stall_top(_: *mut c_void, _: u32) -> u32 {
        NONE
    }
    unsafe extern "C" fn stall_thread(_: *mut c_void, _: u32) {}
    static STALL: IrqCallbacks = IrqCallbacks {
        mask: stall_ok,
        unmask: stall_unmask,
        top: stall_top,
        thread: stall_thread,
    };
    struct StallGuard(*mut c_void);
    impl Drop for StallGuard {
        fn drop(&mut self) {
            owner_closed(self.0);
            // SAFETY: reverses the `fixture_irq_regs(Some(regs))` of the test.
            unsafe { fixture_irq_regs(None) };
        }
    }
    let (owner, pci) = (0x7f00usize as *mut c_void, 0x7f10usize as *mut c_void);
    // SAFETY: a static register model, removed by the guard.
    unsafe { fixture_irq_regs(Some(regs)) };
    let e = top_slot(owner as usize, pci as usize, 1 << 12, 12, u32::MAX);
    let _guard = StallGuard(owner);
    e.inner.store(core::ptr::from_ref(&STALL).cast_mut(), Ordering::Release);
    e.stuck.store(PMC_BIT_PFIFO, Ordering::Release);

    STALL_RC.store(-5i32 as u32, Ordering::Release);
    for owner_arm in [true, false] {
        // SAFETY: the slot belongs to this test, and its stall callbacks are static.
        assert_eq!(unsafe { unmask_mode(ctx_of(e), owner_arm) }, -5);
        assert_eq!(WRITES.load(Ordering::Acquire), 0, "no enable and no MSI re-arm, {owner_arm}");
        assert!(!e.on.load(Ordering::Acquire));
        assert_eq!(e.mask.load(Ordering::Acquire), 1 << 12);
        assert_eq!(e.stuck.load(Ordering::Acquire), PMC_BIT_PFIFO);
    }

    STALL_RC.store(0, Ordering::Release);
    // SAFETY: as above.
    assert_eq!(unsafe { unmask_mode(ctx_of(e), true) }, 0);
    assert_eq!(ENABLED.load(Ordering::Acquire), (1 << 12) | PMC_BIT_PFIFO);
    assert!(e.on.load(Ordering::Acquire));
    assert_eq!(e.stuck.load(Ordering::Acquire), 0);
}
