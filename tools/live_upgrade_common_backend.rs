//! Disposable host-only common backend experiment. No GPU or kernel API.
//! Two builds use different representations of typed resources. The frontend
//! retains an independently maintained logical inventory, owners and tickets.
//! Fixed-size versioned frames, monotonic request IDs, bounded resource count.
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

const VERSION: u64 = 1;
const IMPLEMENTATION: u64 = if cfg!(backend_v2) { 2 } else { 1 };
const MAX: usize = 32;
const OK: u64 = 0;
const DENIED: u64 = 1;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid common backend protocol",
    )
}

fn send<const N: usize>(out: &mut impl Write, frame: [u64; N]) -> io::Result<()> {
    for value in frame {
        out.write_all(&value.to_le_bytes())?;
    }
    out.flush()
}

fn recv<const N: usize>(input: &mut impl Read) -> io::Result<Option<[u64; N]>> {
    let mut frame = [0; N];
    for (i, word) in frame.iter_mut().enumerate() {
        let mut bytes = [0; 8];
        if i == 0 {
            if input.read(&mut bytes[..1])? == 0 {
                return Ok(None);
            }
            input.read_exact(&mut bytes[1..])?;
        } else {
            input.read_exact(&mut bytes)?;
        }
        *word = u64::from_le_bytes(bytes);
    }
    Ok(Some(frame))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resource {
    Buffer { value: u64, writes: u64 },
    Timeline { completed: u64 },
}

impl Resource {
    fn from_words(kind: u64, a: u64, b: u64) -> Option<Self> {
        match kind {
            1 => Some(Self::Buffer {
                value: a,
                writes: b,
            }),
            2 if b == 0 => Some(Self::Timeline { completed: a }),
            _ => None,
        }
    }
    fn words(self) -> [u64; 3] {
        match self {
            Self::Buffer { value, writes } => [1, value, writes],
            Self::Timeline { completed } => [2, completed, 0],
        }
    }
    fn update(self, value: u64) -> Option<Self> {
        match self {
            Self::Buffer { writes, .. } => Some(Self::Buffer {
                value,
                writes: writes.checked_add(1)?,
            }),
            Self::Timeline { completed } if value > completed => {
                Some(Self::Timeline { completed: value })
            }
            _ => None,
        }
    }
}

// Store data words differently in the second independently compiled worker.
fn representation(mut words: [u64; 3]) -> [u64; 3] {
    if IMPLEMENTATION == 2 {
        words[1] = !words[1];
        words[2] = !words[2];
    }
    words
}

fn worker(fault: u64) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut map = BTreeMap::<u64, [u64; 3]>::new();
    let mut last = 0;
    while let Some([id, version, op, h, kind, a, b]) = recv::<7>(&mut input)? {
        if id <= last || version != VERSION {
            return Err(invalid());
        }
        last = id;
        let mut reply = [id, VERSION, OK, 0, 0, 0, 0];
        match op {
            0 if [h, kind, a, b] == [0; 4] => {
                reply[3] = IMPLEMENTATION;
                reply[4] = MAX as u64;
                if fault == 4 {
                    reply[1] = 99;
                }
            }
            // Restore a previously absent logical object.
            1 if h != 0 && !map.contains_key(&h) && map.len() < MAX => {
                if let Some(state) = Resource::from_words(kind, a, b) {
                    if fault == 1 {
                        return Ok(());
                    }
                    let mut words = state.words();
                    if fault == 2 {
                        words[1] ^= 1;
                    }
                    if fault == 6 {
                        words = [if kind == 1 { 2 } else { 1 }, a, 0];
                    }
                    if fault != 5 {
                        map.insert(h, representation(words));
                    }
                    if fault == 3 && map.len() == 1 && h != u64::MAX {
                        map.insert(u64::MAX, representation(words));
                    }
                    // A faulty worker may claim success; enumeration is separate.
                    reply[3..].copy_from_slice(&[h, kind, a, b]);
                } else {
                    reply[2] = DENIED;
                }
            }
            2 if [h, kind, a, b] == [0; 4] => {
                reply[3] = map.len() as u64;
            }
            3 if [kind, a, b] == [0; 3] && h < MAX as u64 => {
                if let Some((&handle, &stored)) = map.iter().nth(h as usize) {
                    let [k, x, y] = representation(stored);
                    reply[3..].copy_from_slice(&[handle, k, x, y]);
                } else {
                    reply[2] = DENIED;
                }
            }
            4 if kind == 0 && b == 0 => {
                let next = map.get(&h).and_then(|stored| {
                    let [k, x, y] = representation(*stored);
                    Resource::from_words(k, x, y)?.update(a)
                });
                if let Some(state) = next {
                    let [k, x, y] = state.words();
                    map.insert(h, representation(state.words()));
                    reply[3..].copy_from_slice(&[h, k, x, y]);
                } else {
                    reply[2] = DENIED;
                }
            }
            5 if [kind, a, b] == [0; 3] && map.remove(&h).is_some() => {
                reply[3] = h;
            }
            _ => reply[2] = DENIED,
        }
        if fault == 7 && op == 0 {
            reply[0] = id.checked_add(1).ok_or_else(invalid)?;
        }
        send(&mut output, reply)?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.as_slice() {
        [_, mode, fault] if mode == "--worker" => worker(
            fault
                .parse::<u64>()
                .ok()
                .filter(|&n| n <= 7)
                .ok_or_else(invalid)?,
        ),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(2);
    const BUSY: u64 = 3;
    const FAILED: u64 = 4;

    struct Backend {
        child: Child,
        socket: UnixStream,
        next: u64,
    }

    impl Backend {
        fn spawn(path: &Path, implementation: u64, fault: u64) -> io::Result<Self> {
            let (socket, peer) = UnixStream::pair()?;
            socket.set_write_timeout(Some(TIMEOUT))?;
            let stdin: OwnedFd = peer.try_clone()?.into();
            let stdout: OwnedFd = peer.into();
            let child = Command::new(path)
                .arg("--worker")
                .arg(fault.to_string())
                .stdin(Stdio::from(stdin))
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::null())
                .spawn()?;
            let mut this = Self {
                child,
                socket,
                next: 1,
            };
            if this.rpc(0, 0, [0; 3])? != [implementation, MAX as u64, 0, 0] {
                return Err(invalid());
            }
            Ok(this)
        }
        fn rpc(&mut self, op: u64, handle: u64, [k, a, b]: [u64; 3]) -> io::Result<[u64; 4]> {
            let id = self.next;
            self.next = id.checked_add(1).ok_or_else(invalid)?;
            send(&mut self.socket, [id, VERSION, op, handle, k, a, b])?;
            // Fixed overall deadline, not a fresh timeout for each byte.
            let end = Instant::now() + TIMEOUT;
            let mut bytes = [0; 56];
            let mut offset = 0;
            while offset < bytes.len() {
                let remaining = end
                    .checked_duration_since(Instant::now())
                    .ok_or_else(invalid)?;
                self.socket
                    .set_read_timeout(Some(remaining.max(Duration::from_micros(1))))?;
                let n = self.socket.read(&mut bytes[offset..])?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                offset += n;
            }
            let words: [u64; 7] = std::array::from_fn(|i| {
                u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap())
            });
            if words[..3] != [id, VERSION, OK] {
                return Err(invalid());
            }
            Ok(words[3..].try_into().unwrap())
        }
        fn restore(&mut self, h: u64, state: Resource) -> io::Result<()> {
            let [k, a, b] = state.words();
            if self.rpc(1, h, [k, a, b])? != [h, k, a, b] {
                return Err(invalid());
            }
            Ok(())
        }
        fn inventory(&mut self) -> io::Result<BTreeMap<u64, Resource>> {
            let [count, a, b, c] = self.rpc(2, 0, [0; 3])?;
            if count > MAX as u64 || [a, b, c] != [0; 3] {
                return Err(invalid());
            }
            let mut observed = BTreeMap::new();
            let mut last = 0;
            for i in 0..count {
                let [h, k, a, b] = self.rpc(3, i, [0; 3])?;
                if h <= last {
                    return Err(invalid());
                }
                observed.insert(h, Resource::from_words(k, a, b).ok_or_else(invalid)?);
                last = h;
            }
            if self.rpc(2, 0, [0; 3])? != [count, 0, 0, 0] {
                return Err(invalid());
            }
            Ok(observed)
        }
    }
    impl Drop for Backend {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    struct Entry {
        owners: BTreeSet<u64>,
        state: Resource,
    }
    struct Frontend {
        backend: Backend,
        candidate: PathBuf,
        generation: u64,
        next_handle: u64,
        next_ticket: u64,
        entries: BTreeMap<u64, Entry>,
        tickets: BTreeMap<u64, (u64, u64)>,
        draining: bool,
        poisoned: bool,
    }
    impl Frontend {
        fn new(old: &Path, candidate: PathBuf) -> Self {
            Self {
                backend: Backend::spawn(old, 1, 0).unwrap(),
                candidate,
                generation: 1,
                next_handle: 1,
                next_ticket: 1,
                entries: BTreeMap::new(),
                tickets: BTreeMap::new(),
                draining: false,
                poisoned: false,
            }
        }
        fn expected(&self) -> BTreeMap<u64, Resource> {
            self.entries.iter().map(|(&h, e)| (h, e.state)).collect()
        }
        fn verify(&mut self) -> bool {
            let expected = self.expected();
            if self.backend.inventory().ok() != Some(expected) {
                self.poisoned = true;
            }
            !self.poisoned
        }
        fn owns(&self, c: u64, h: u64) -> bool {
            self.entries.get(&h).is_some_and(|e| e.owners.contains(&c))
        }
        fn create(&mut self, c: u64, state: Resource) -> Result<u64, u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            if self.draining {
                return Err(BUSY);
            }
            if c == 0 || self.entries.len() >= MAX {
                return Err(DENIED);
            }
            let h = self.next_handle;
            let next = h.checked_add(1).ok_or(FAILED)?;
            if self.backend.restore(h, state).is_err() {
                self.poisoned = true;
                return Err(FAILED);
            }
            self.entries.insert(
                h,
                Entry {
                    owners: BTreeSet::from([c]),
                    state,
                },
            );
            self.next_handle = next;
            if !self.verify() {
                return Err(FAILED);
            }
            Ok(h)
        }
        fn share(&mut self, c: u64, h: u64, other: u64) -> Result<(), u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            if self.draining {
                return Err(BUSY);
            }
            if !self.owns(c, h) || other == 0 {
                return Err(DENIED);
            }
            self.entries.get_mut(&h).unwrap().owners.insert(other);
            Ok(())
        }
        fn read(&mut self, c: u64, h: u64) -> Result<Resource, u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            if !self.owns(c, h) {
                return Err(DENIED);
            }
            if !self.verify() {
                return Err(FAILED);
            }
            Ok(self.entries[&h].state)
        }
        fn admit(&mut self, c: u64, h: u64) -> Result<u64, u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            if self.draining {
                return Err(BUSY);
            }
            if !self.owns(c, h) {
                return Err(DENIED);
            }
            let t = self.next_ticket;
            self.next_ticket = t.checked_add(1).ok_or(FAILED)?;
            self.tickets.insert(t, (c, h));
            Ok(t)
        }
        fn complete(&mut self, c: u64, t: u64, value: u64) -> Result<Resource, u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            let &(owner, h) = self.tickets.get(&t).ok_or(DENIED)?;
            if owner != c || !self.owns(c, h) {
                return Err(DENIED);
            }
            let expected = self.entries[&h].state.update(value).ok_or(DENIED)?;
            let [k, a, b] = expected.words();
            if self.backend.rpc(4, h, [0, value, 0]).ok() != Some([h, k, a, b]) {
                self.poisoned = true;
                return Err(FAILED);
            }
            self.entries.get_mut(&h).unwrap().state = expected;
            self.tickets.remove(&t);
            if !self.verify() {
                return Err(FAILED);
            }
            Ok(expected)
        }
        // Cancellation relinquishes only an unexecuted admission ticket;
        // it never changes resource contents or another owner's ticket.
        fn cancel(&mut self, c: u64, t: u64) -> Result<(), u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            let &(owner, h) = self.tickets.get(&t).ok_or(DENIED)?;
            if owner != c || !self.owns(c, h) {
                return Err(DENIED);
            }
            self.tickets.remove(&t);
            Ok(())
        }
        fn close(&mut self, c: u64, h: u64) -> Result<(), u64> {
            if self.poisoned {
                return Err(FAILED);
            }
            if self.draining {
                return Err(BUSY);
            }
            if !self.owns(c, h) {
                return Err(DENIED);
            }
            if self.tickets.values().any(|&p| p == (c, h)) {
                return Err(BUSY);
            }
            let entry = self.entries.get_mut(&h).unwrap();
            if entry.owners.len() == 1 {
                if self.backend.rpc(5, h, [0; 3]).ok() != Some([h, 0, 0, 0]) {
                    self.poisoned = true;
                    return Err(FAILED);
                }
                self.entries.remove(&h);
            } else {
                entry.owners.remove(&c);
            }
            if !self.verify() {
                return Err(FAILED);
            }
            Ok(())
        }
        fn drain(&mut self) -> Result<(), u64> {
            if self.poisoned || self.generation != 1 {
                return Err(FAILED);
            }
            self.draining = true;
            Ok(())
        }
        fn switch(&mut self, fault: u64) -> Result<(), u64> {
            self.switch_with_interleave(fault, |_, _, _| {})
        }
        fn switch_with_interleave(
            &mut self,
            fault: u64,
            mut interleave: impl FnMut(bool, &mut Backend, &mut Backend),
        ) -> Result<(), u64> {
            if self.poisoned || !self.draining || self.generation != 1 {
                return Err(FAILED);
            }
            if !self.tickets.is_empty() {
                return Err(BUSY);
            }
            if !self.verify() {
                return Err(FAILED);
            }
            let expected = self.expected();
            let staged = (|| -> io::Result<Backend> {
                let mut candidate = Backend::spawn(&self.candidate, 2, fault)?;
                for (&h, &state) in &expected {
                    candidate.restore(h, state)?;
                }
                if candidate.inventory()? != expected {
                    return Err(invalid());
                }
                Ok(candidate)
            })();
            // Check old and candidate again, after staging. Still a
            // non-atomic liveness observation, not a hardware guarantee.
            if !self.verify() {
                return Err(FAILED);
            }
            let mut candidate = match staged {
                Ok(candidate) => candidate,
                Err(_) => {
                    self.draining = false;
                    return Err(DENIED);
                }
            };
            interleave(false, &mut self.backend, &mut candidate);
            let inventory_matches = candidate.inventory().ok() == Some(expected);
            interleave(true, &mut self.backend, &mut candidate);
            // Revalidate the original even when the candidate inventory failed.
            if !self.verify() {
                return Err(FAILED);
            }
            // Check candidate liveness after the original's final inventory.
            if !inventory_matches || candidate.child.try_wait().ok() != Some(None) {
                self.draining = false;
                return Err(DENIED);
            }
            self.backend = candidate;
            self.generation = 2;
            self.draining = false;
            Ok(())
        }
    }

    fn fixture() -> Frontend {
        let old = PathBuf::from(std::env::var_os("NVDRIVER_COMMON_WORKER_1").unwrap());
        let new = PathBuf::from(std::env::var_os("NVDRIVER_COMMON_WORKER_2").unwrap());
        Frontend::new(&old, new)
    }
    fn buffer(value: u64, writes: u64) -> Resource {
        Resource::Buffer { value, writes }
    }
    fn timeline(completed: u64) -> Resource {
        Resource::Timeline { completed }
    }

    #[test]
    fn one_worker_migrates_typed_shared_and_private_state() {
        let f = Arc::new(Mutex::new(fixture()));
        let (h, t, private, old) = {
            let mut f = f.lock().unwrap();
            let h = f.create(1, buffer(11, 0)).unwrap();
            let t = f.create(2, timeline(3)).unwrap();
            let private = f.create(1, buffer(99, 0)).unwrap();
            f.share(1, h, 2).unwrap();
            (h, t, private, f.backend.child.id())
        };
        let gate = Arc::new(std::sync::Barrier::new(2));
        let (a, b) = std::thread::scope(|s| {
            let x = f.clone();
            let g = gate.clone();
            let a = s.spawn(move || {
                g.wait();
                x.lock().unwrap().admit(1, h).unwrap()
            });
            let y = f.clone();
            let b = s.spawn(move || {
                gate.wait();
                y.lock().unwrap().admit(2, t).unwrap()
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let mut f = f.lock().unwrap();
        f.drain().unwrap();
        assert_eq!(f.switch(0), Err(BUSY));
        assert_eq!(f.admit(2, h), Err(BUSY));
        assert_eq!(f.complete(2, a, 50), Err(DENIED));
        assert_eq!(f.complete(1, a, 44), Ok(buffer(44, 1)));
        assert_eq!(f.complete(2, b, 8), Ok(timeline(8)));
        f.switch(0).unwrap();
        assert_ne!(f.backend.child.id(), old);
        assert_eq!(f.backend.inventory().unwrap().len(), 3);
        assert_eq!(f.read(1, h), Ok(buffer(44, 1)));
        assert_eq!(f.read(2, h), Ok(buffer(44, 1)));
        assert_eq!(f.read(2, t), Ok(timeline(8)));
        assert_eq!(f.read(2, private), Err(DENIED));
        let t2 = f.admit(2, t).unwrap();
        assert_eq!(f.complete(2, t2, 7), Err(DENIED));
        assert_eq!(f.complete(2, t2, 9), Ok(timeline(9)));
        f.close(1, h).unwrap();
        assert_eq!(f.read(2, h), Ok(buffer(44, 1)));
        f.close(2, h).unwrap();
        assert!(!f.backend.inventory().unwrap().contains_key(&h));
        println!(
            "single common worker {old} -> {}; three typed resources preserved; timeline 8 -> 9",
            f.backend.child.id()
        );
    }

    #[test]
    fn corrupt_extra_exited_or_incompatible_candidate_keeps_original() {
        let mut f = fixture();
        let h = f.create(1, buffer(42, 0)).unwrap();
        let t = f.create(2, timeline(7)).unwrap();
        let old = f.backend.child.id();
        for fault in 1..=7 {
            f.drain().unwrap();
            assert_eq!(f.switch(fault), Err(DENIED));
            assert_eq!(f.generation, 1);
            assert_eq!(f.backend.child.id(), old);
            assert_eq!(f.read(1, h), Ok(buffer(42, 0)));
            assert_eq!(f.read(2, t), Ok(timeline(7)));
        }
        f.drain().unwrap();
        f.switch(0).unwrap();
    }

    #[test]
    fn exhausted_timeline_ticket_can_be_cancelled_by_owner_during_drain() {
        let mut f = fixture();
        let h = f.create(1, timeline(2)).unwrap();
        f.share(1, h, 2).unwrap();
        let a = f.admit(1, h).unwrap();
        let b = f.admit(2, h).unwrap();
        f.drain().unwrap();
        assert_eq!(f.complete(1, a, u64::MAX), Ok(timeline(u64::MAX)));
        assert_eq!(f.complete(2, b, u64::MAX), Err(DENIED));
        assert_eq!(f.switch(0), Err(BUSY));
        assert_eq!(f.cancel(1, b), Err(DENIED));
        assert_eq!(f.cancel(2, b), Ok(()));
        assert_eq!(f.cancel(2, b), Err(DENIED));
        assert_eq!(f.complete(2, b, u64::MAX), Err(DENIED));
        assert_eq!(f.switch(0), Ok(()));
        assert_eq!(f.read(2, h), Ok(timeline(u64::MAX)));
        assert_eq!(f.close(2, h), Ok(()));
    }

    #[test]
    fn candidate_exit_after_final_readback_cannot_commit() {
        let mut f = fixture();
        let h = f.create(1, buffer(42, 0)).unwrap();
        f.drain().unwrap();
        let result = f.switch_with_interleave(0, |after_readback, _, candidate| {
            if after_readback {
                candidate.child.kill().unwrap();
                candidate.child.wait().unwrap();
            }
        });
        assert_eq!(result, Err(DENIED));
        assert_eq!(f.generation, 1);
        assert_eq!(f.read(1, h), Ok(buffer(42, 0)));
        assert!(f.admit(1, h).is_ok());
    }

    #[test]
    fn both_workers_exit_during_candidate_check_never_reopens_admission() {
        let mut f = fixture();
        let h = f.create(1, buffer(42, 0)).unwrap();
        f.drain().unwrap();
        let result = f.switch_with_interleave(0, |after_readback, original, candidate| {
            if !after_readback {
                candidate.child.kill().unwrap();
                candidate.child.wait().unwrap();
                original.child.kill().unwrap();
                original.child.wait().unwrap();
            }
        });
        assert_eq!(result, Err(FAILED));
        assert!(f.poisoned);
        assert_eq!(f.admit(1, h), Err(FAILED));
    }

    #[test]
    fn omitted_or_extra_original_inventory_is_not_trusted() {
        for extra in [false, true] {
            let mut f = fixture();
            let h = f.create(1, buffer(42, 0)).unwrap();
            if extra {
                f.backend.restore(99, timeline(8)).unwrap();
            } else {
                f.backend.rpc(5, h, [0; 3]).unwrap();
            }
            f.drain().unwrap();
            assert_eq!(f.switch(0), Err(FAILED));
            assert_eq!(f.generation, 1);
            assert_eq!(f.read(1, h), Err(FAILED));
        }
    }

    #[test]
    fn active_worker_death_and_capacity_fail_closed() {
        let mut f = fixture();
        for i in 0..MAX {
            f.create(1, buffer(i as u64, 0)).unwrap();
        }
        assert_eq!(f.create(1, buffer(99, 0)), Err(DENIED));
        f.backend.child.kill().unwrap();
        f.backend.child.wait().unwrap();
        f.drain().unwrap();
        assert_eq!(f.switch(0), Err(FAILED));
        assert_eq!(f.generation, 1);
    }
}
