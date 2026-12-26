//! Host-only multi-client fixture; no kernel/DRM access. Each logical
//! resource uses a separate scalar worker process from the existing model.
//! All state-changing operations and group switch commit share one lock.
//! Socket identity is assigned by the fixture, never supplied in a frame.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::thread;

const DENIED: u64 = 1;
const BUSY: u64 = 3;
const FAILED: u64 = 4;

struct Resource {
    owners: BTreeSet<u64>,
    worker: Backend,
}
struct Registry {
    paths: [PathBuf; 2],
    generation: u64,
    next_handle: u64,
    next_ticket: u64,
    resources: BTreeMap<u64, Resource>,
    pending: BTreeMap<u64, (u64, u64)>,
    clients: BTreeSet<u64>,
    used_clients: BTreeSet<u64>,
    draining: bool,
    poisoned: bool,
}

impl Registry {
    fn new(paths: [PathBuf; 2]) -> Self {
        Self {
            paths,
            generation: 1,
            next_handle: 1,
            next_ticket: 1,
            resources: BTreeMap::new(),
            pending: BTreeMap::new(),
            clients: BTreeSet::new(),
            used_clients: BTreeSet::new(),
            draining: false,
            poisoned: false,
        }
    }
    fn reply(&self, id: u64, status: u64, value: u64, seq: u64) -> Reply {
        [id, status, self.generation, value, seq]
    }
    fn owns(&self, client: u64, handle: u64) -> bool {
        self.resources
            .get(&handle)
            .is_some_and(|r| r.owners.contains(&client))
    }
    fn failed(&mut self, id: u64) -> Reply {
        self.poisoned = true;
        self.reply(id, FAILED, 0, 0)
    }
    fn rpc(&mut self, handle: u64, request: Request) -> io::Result<State> {
        self.resources
            .get_mut(&handle)
            .ok_or_else(invalid)?
            .worker
            .state_rpc(request)
    }
    fn dispatch(&mut self, client: u64, [id, op, handle, arg]: Request) -> Reply {
        if self.poisoned {
            return self.reply(id, FAILED, 0, 0);
        }
        if !self.clients.contains(&client) || id == 0 {
            return self.reply(id, DENIED, 0, 0);
        }
        // Admission closes for new mutations. Already admitted tickets can
        // complete, and read-only observation is permitted during drain.
        if self.draining && op != 3 && op != 5 {
            return self.reply(id, BUSY, 0, 0);
        }
        match op {
            1 if handle == 0 => {
                let h = self.next_handle;
                let Some(next) = h.checked_add(1) else {
                    return self.failed(id);
                };
                let path = &self.paths[(self.generation - 1) as usize];
                let staged = (|| -> io::Result<Backend> {
                    let mut worker = Backend::spawn(path, self.generation, 0)?;
                    if worker.state_rpc([2, arg, 0, 0])? != (arg, 0)
                        || worker.state_rpc([1, 0, 0, 0])? != (arg, 0)
                    {
                        return Err(invalid());
                    }
                    Ok(worker)
                })();
                match staged {
                    Ok(worker) => {
                        self.resources.insert(
                            h,
                            Resource {
                                owners: BTreeSet::from([client]),
                                worker,
                            },
                        );
                        self.next_handle = next;
                        self.reply(id, OK, h, 0)
                    }
                    Err(_) => self.reply(id, FAILED, 0, 0),
                }
            }
            2 if self.owns(client, handle) && self.clients.contains(&arg) => {
                self.resources.get_mut(&handle).unwrap().owners.insert(arg);
                self.reply(id, OK, handle, 0)
            }
            3 if self.owns(client, handle) && arg == 0 => match self.rpc(handle, [1, 0, 0, 0]) {
                Ok((value, seq)) => self.reply(id, OK, value, seq),
                Err(_) => self.failed(id),
            },
            4 if self.owns(client, handle) && arg == 0 => {
                let ticket = self.next_ticket;
                let Some(next) = ticket.checked_add(1) else {
                    return self.failed(id);
                };
                self.pending.insert(ticket, (client, handle));
                self.next_ticket = next;
                self.reply(id, OK, ticket, 0)
            }
            5 => {
                // Here handle is the ticket; the resource is bound at admission.
                let Some(&(owner, resource)) = self.pending.get(&handle) else {
                    return self.reply(id, DENIED, 0, 0);
                };
                if owner != client || !self.owns(client, resource) {
                    return self.reply(id, DENIED, 0, 0);
                }
                match self.rpc(resource, [3, arg, 0, 0]) {
                    Ok((value, seq)) => {
                        self.pending.remove(&handle);
                        self.reply(id, OK, value, seq)
                    }
                    Err(_) => self.failed(id),
                }
            }
            6 if self.owns(client, handle) && arg == 0 => {
                if self
                    .pending
                    .values()
                    .any(|&(c, h)| c == client && h == handle)
                {
                    return self.reply(id, BUSY, 0, 0);
                }
                let r = self.resources.get_mut(&handle).unwrap();
                r.owners.remove(&client);
                if r.owners.is_empty() {
                    self.resources.remove(&handle);
                }
                self.reply(id, OK, handle, 0)
            }
            _ => self.reply(id, DENIED, 0, 0),
        }
    }
    fn register(&mut self, client: u64) -> bool {
        if self.draining || self.poisoned || client == 0 || !self.used_clients.insert(client) {
            return false;
        }
        self.clients.insert(client)
    }
    fn disconnect(&mut self, client: u64) {
        self.clients.remove(&client);
        if self.pending.values().any(|&(c, _)| c == client) {
            // Unknown outstanding outcome; do not fabricate completion or
            // retire resources that still have an admitted ticket.
            self.poisoned = true;
            return;
        }
        self.resources.retain(|_, r| {
            r.owners.remove(&client);
            !r.owners.is_empty()
        });
    }
    fn begin_drain(&mut self) -> u64 {
        if self.poisoned || self.generation != 1 {
            return FAILED;
        }
        self.draining = true;
        OK
    }
    fn switch(&mut self, fail_handle: Option<u64>) -> u64 {
        if self.poisoned || !self.draining || self.generation != 1 {
            return FAILED;
        }
        if !self.pending.is_empty() {
            return BUSY;
        }
        let mut snapshots = BTreeMap::new();
        for (&h, r) in &mut self.resources {
            match r.worker.state_rpc([1, 0, 0, 0]) {
                Ok(state) => {
                    snapshots.insert(h, state);
                }
                Err(_) => {
                    self.poisoned = true;
                    return FAILED;
                }
            }
        }
        let staged = (|| -> io::Result<BTreeMap<u64, Backend>> {
            let mut staged = BTreeMap::new();
            for (&h, &state) in &snapshots {
                let mut worker = Backend::spawn(
                    &self.paths[1],
                    2,
                    if Some(h) == fail_handle { 2 } else { 0 },
                )?;
                if worker.state_rpc([2, state.0, state.1, 0])? != state
                    || worker.state_rpc([1, 0, 0, 0])? != state
                    || worker.child.try_wait()?.is_some()
                {
                    return Err(invalid());
                }
                staged.insert(h, worker);
            }
            Ok(staged)
        })();
        // Recheck the entire original group before either outcome. No client
        // command can interleave with the staging or group commit.
        for (&h, r) in &mut self.resources {
            if r.worker.state_rpc([1, 0, 0, 0]).ok() != snapshots.get(&h).copied() {
                self.poisoned = true;
                return FAILED;
            }
        }
        let Ok(staged) = staged else {
            self.draining = false;
            return DENIED;
        };
        for (h, worker) in staged {
            self.resources.get_mut(&h).unwrap().worker = worker;
        }
        self.generation = 2;
        self.draining = false;
        OK
    }
}

type Shared = Arc<Mutex<Registry>>;
fn attach(registry: &Shared, client: u64) -> (UnixStream, thread::JoinHandle<io::Result<()>>) {
    let (connection, mut peer) = UnixStream::pair().unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(12)))
        .unwrap();
    connection.set_write_timeout(Some(TIMEOUT)).unwrap();
    peer.set_write_timeout(Some(TIMEOUT)).unwrap();
    assert!(registry.lock().unwrap().register(client));
    let r = Arc::clone(registry);
    let task = thread::spawn(move || {
        let result = (|| -> io::Result<()> {
            let mut last = 0;
            while let Some(request) = receive::<4>(&mut peer)? {
                // Per-connection strictly increasing IDs, no silent replay.
                if request[0] <= last {
                    return Err(invalid());
                }
                last = request[0];
                let reply = r.lock().map_err(|_| invalid())?.dispatch(client, request);
                send(&mut peer, reply)?;
            }
            Ok(())
        })();
        r.lock().map_err(|_| invalid())?.disconnect(client);
        result
    });
    (connection, task)
}

struct Client {
    connection: UnixStream,
    next: u64,
}
impl Client {
    fn new(connection: UnixStream) -> Self {
        Self {
            connection,
            next: 1,
        }
    }
    fn call(&mut self, op: u64, h: u64, arg: u64) -> Reply {
        let id = self.next;
        self.next += 1;
        send(&mut self.connection, [id, op, h, arg]).unwrap();
        let reply = receive::<5>(&mut self.connection).unwrap().unwrap();
        assert_eq!(reply[0], id);
        reply
    }
}
fn fixture() -> Shared {
    let paths = ["NVDRIVER_MODEL_WORKER_1", "NVDRIVER_MODEL_WORKER_2"].map(|name| {
        PathBuf::from(std::env::var_os(name).expect("explicit fixture executable required"))
    });
    Arc::new(Mutex::new(Registry::new(paths)))
}
fn pids(r: &Shared) -> BTreeMap<u64, u32> {
    r.lock()
        .unwrap()
        .resources
        .iter()
        .map(|(&h, v)| (h, v.worker.child.id()))
        .collect()
}

#[test]
fn concurrent_clients_keep_private_shared_resources_and_connections() {
    let r = fixture();
    let (a, ta) = attach(&r, 1);
    let (b, tb) = attach(&r, 2);
    let mut a = Client::new(a);
    let mut b = Client::new(b);
    let private = a.call(1, 0, 11)[3];
    let shared = a.call(1, 0, 22)[3];
    let other = b.call(1, 0, 33)[3];
    assert_eq!(a.call(2, shared, 2)[1], OK);
    assert_eq!(b.call(3, private, 0)[1], DENIED);
    assert_eq!(a.call(3, other, 0)[1], DENIED);
    // Simultaneous admission on two real sockets.
    let (mut a, ticket_a, mut b, ticket_b) = thread::scope(|s| {
        let gate = Arc::new(std::sync::Barrier::new(2));
        let ga = gate.clone();
        let x = s.spawn(move || {
            ga.wait();
            let t = a.call(4, shared, 0);
            assert_eq!(t[1], OK);
            (a, t[3])
        });
        let y = s.spawn(move || {
            gate.wait();
            let t = b.call(4, other, 0);
            assert_eq!(t[1], OK);
            (b, t[3])
        });
        let (a, at) = x.join().unwrap();
        let (b, bt) = y.join().unwrap();
        (a, at, b, bt)
    });
    assert_ne!(ticket_a, ticket_b);
    let old = pids(&r);
    assert_eq!(r.lock().unwrap().begin_drain(), OK);
    assert_eq!(r.lock().unwrap().switch(None), BUSY);
    assert_eq!(a.call(4, shared, 0)[1], BUSY);
    assert_eq!(b.call(5, ticket_a, 9)[1], DENIED);
    assert_eq!(a.call(5, ticket_a, 44)[3..], [44, 1]);
    assert_eq!(b.call(5, ticket_b, 55)[3..], [55, 1]);
    assert_eq!(r.lock().unwrap().switch(None), OK);
    let new = pids(&r);
    assert_eq!(new.len(), 3);
    assert!(old.iter().all(|(h, p)| new[h] != *p));
    assert_eq!(a.call(3, private, 0)[2..], [2, 11, 0]);
    assert_eq!(a.call(3, shared, 0)[2..], [2, 44, 1]);
    assert_eq!(b.call(3, shared, 0)[2..], [2, 44, 1]);
    assert_eq!(b.call(3, other, 0)[2..], [2, 55, 1]);
    assert_eq!(b.call(3, private, 0)[1], DENIED);
    assert_eq!(a.call(6, shared, 0)[1], OK);
    assert_eq!(b.call(3, shared, 0)[2..], [2, 44, 1]);
    let t = b.call(4, shared, 0)[3];
    assert_eq!(b.call(5, t, 66)[2..], [2, 66, 2]);
    println!(
        "two client sockets retained; three resources migrated; old workers={old:?}, new={new:?}"
    );
    drop(a);
    drop(b);
    ta.join().unwrap().unwrap();
    tb.join().unwrap().unwrap();
    assert!(r.lock().unwrap().resources.is_empty());
}
#[test]
fn late_candidate_failure_preserves_entire_original_group() {
    let r = fixture();
    let (a, ta) = attach(&r, 1);
    let (b, tb) = attach(&r, 2);
    let mut a = Client::new(a);
    let mut b = Client::new(b);
    let h = a.call(1, 0, 11)[3];
    let h2 = b.call(1, 0, 22)[3];
    let old = pids(&r);
    assert_eq!(r.lock().unwrap().begin_drain(), OK);
    assert_eq!(r.lock().unwrap().switch(Some(h2)), DENIED);
    assert_eq!(pids(&r), old);
    assert_eq!(a.call(3, h, 0)[2..], [1, 11, 0]);
    assert_eq!(b.call(3, h2, 0)[2..], [1, 22, 0]);
    let t = b.call(4, h2, 0)[3];
    assert_eq!(b.call(5, t, 33)[3..], [33, 1]);
    assert_eq!(r.lock().unwrap().begin_drain(), OK);
    assert_eq!(r.lock().unwrap().switch(None), OK);
    assert_eq!(b.call(3, h2, 0)[2..], [2, 33, 1]);
    drop(a);
    drop(b);
    ta.join().unwrap().unwrap();
    tb.join().unwrap().unwrap();
}
#[test]
fn disconnected_pending_owner_blocks_switch() {
    let r = fixture();
    let (a, ta) = attach(&r, 1);
    let (b, tb) = attach(&r, 2);
    let mut a = Client::new(a);
    let mut b = Client::new(b);
    let h = a.call(1, 0, 12)[3];
    assert_eq!(a.call(2, h, 2)[1], OK);
    assert_eq!(a.call(4, h, 0)[1], OK);
    drop(a);
    ta.join().unwrap().unwrap();
    assert_eq!(r.lock().unwrap().begin_drain(), FAILED);
    assert_eq!(b.call(3, h, 0)[1], FAILED);
    assert_eq!(r.lock().unwrap().resources.len(), 1);
    drop(b);
    tb.join().unwrap().unwrap();
}
#[test]
fn repeated_connection_request_id_does_not_reexecute() {
    let r = fixture();
    let (mut a, ta) = attach(&r, 1);
    send(&mut a, [1, 1, 0, 12]).unwrap();
    assert_eq!(receive::<5>(&mut a).unwrap().unwrap()[1], OK);
    send(&mut a, [1, 1, 0, 99]).unwrap();
    assert!(receive::<5>(&mut a).unwrap().is_none());
    assert!(ta.join().unwrap().is_err());
    let r = r.lock().unwrap();
    assert_eq!(r.next_handle, 2);
    assert!(r.resources.is_empty());
}

#[test]
fn lost_active_worker_refuses_group_commit() {
    let r = fixture();
    let (a, ta) = attach(&r, 1);
    let (b, tb) = attach(&r, 2);
    let mut a = Client::new(a);
    let mut b = Client::new(b);
    let h = a.call(1, 0, 11)[3];
    let h2 = b.call(1, 0, 22)[3];
    assert_eq!(r.lock().unwrap().begin_drain(), OK);
    {
        let mut state = r.lock().unwrap();
        let dead = &mut state.resources.get_mut(&h2).unwrap().worker.child;
        dead.kill().unwrap();
        dead.wait().unwrap();
        assert_eq!(state.switch(None), FAILED);
        assert_eq!(state.generation, 1);
    }
    assert_eq!(a.call(3, h, 0)[1], FAILED);
    assert_eq!(b.call(3, h2, 0)[1], FAILED);
    drop(a);
    drop(b);
    ta.join().unwrap().unwrap();
    tb.join().unwrap().unwrap();
}

#[test]
fn released_handles_and_client_ids_are_not_reused() {
    let r = fixture();
    let (a, ta) = attach(&r, 1);
    let mut a = Client::new(a);
    let h = a.call(1, 0, 12)[3];
    assert_eq!(a.call(6, h, 0)[1], OK);
    {
        let mut state = r.lock().unwrap();
        assert_eq!(state.begin_drain(), OK);
        assert!(!state.register(2));
        assert_eq!(state.switch(None), OK);
    }
    let fresh = a.call(1, 0, 99);
    assert_eq!(fresh[1..3], [OK, 2]);
    assert_ne!(fresh[3], h);
    assert_eq!(a.call(3, h, 0)[1], DENIED);
    assert_eq!(a.call(3, fresh[3], 0)[2..], [2, 99, 0]);
    drop(a);
    ta.join().unwrap().unwrap();
    assert!(!r.lock().unwrap().register(1));
}
