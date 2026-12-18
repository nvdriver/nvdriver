//! Isolated, host-only model of stable logical handles over versioned backends.
//! No GPU access, kernel module, real DRM fd, DMA mapping or production adapter.
//! Single serialized owner (&mut self); asynchronous work is represented by
//! explicit tickets. A real frontend must enforce this at every entry point.
use std::collections::{BTreeMap, BTreeSet};

type Client = u64;
type Handle = u64;
type Ticket = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Error {
    UnknownHandle,
    NotOwner,
    Busy,
    InvalidGeneration,
    Exhausted,
    StageFailed,
    StateMismatch,
    UnknownTicket,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct State {
    bytes: Vec<u8>,
    fence: u64,
}

// Backend-local slots can change between generations; never expose them
// through the client API.
#[derive(Debug)]
struct Backend {
    generation: u64,
    slots: BTreeMap<u64, State>,
    bindings: BTreeMap<Handle, u64>,
}

impl Backend {
    fn empty(generation: u64) -> Self {
        Self {
            generation,
            slots: BTreeMap::new(),
            bindings: BTreeMap::new(),
        }
    }

    fn bind(&mut self, handle: Handle, state: State) -> Result<(), Error> {
        let slot = handle
            .checked_add(self.generation)
            .ok_or(Error::Exhausted)?;
        if self.bindings.contains_key(&handle) || self.slots.contains_key(&slot) {
            return Err(Error::StateMismatch);
        }
        self.bindings.insert(handle, slot);
        self.slots.insert(slot, state);
        Ok(())
    }

    fn get(&self, handle: Handle) -> Result<&State, Error> {
        self.bindings
            .get(&handle)
            .and_then(|slot| self.slots.get(slot))
            .ok_or(Error::UnknownHandle)
    }

    fn get_mut(&mut self, handle: Handle) -> Result<&mut State, Error> {
        self.bindings
            .get(&handle)
            .and_then(|slot| self.slots.get_mut(slot))
            .ok_or(Error::UnknownHandle)
    }

    fn remove(&mut self, handle: Handle) {
        if let Some(slot) = self.bindings.remove(&handle) {
            self.slots.remove(&slot);
        }
    }
}

struct Frontend {
    backend: Backend,
    owners: BTreeMap<Handle, BTreeSet<Client>>,
    pending: BTreeMap<Ticket, (Client, Handle)>,
    next_handle: Handle,
    next_ticket: Ticket,
}

impl Frontend {
    fn new() -> Self {
        Self {
            backend: Backend::empty(1),
            owners: BTreeMap::new(),
            pending: BTreeMap::new(),
            next_handle: 1,
            next_ticket: 1,
        }
    }

    fn access(&self, client: Client, handle: Handle) -> Result<(), Error> {
        let owners = self.owners.get(&handle).ok_or(Error::UnknownHandle)?;
        if !owners.contains(&client) {
            return Err(Error::NotOwner);
        }
        Ok(())
    }

    fn create(&mut self, client: Client, bytes: Vec<u8>) -> Result<Handle, Error> {
        let handle = self.next_handle;
        let next = handle.checked_add(1).ok_or(Error::Exhausted)?;
        self.backend.bind(handle, State { bytes, fence: 0 })?;
        self.owners.insert(handle, BTreeSet::from([client]));
        self.next_handle = next;
        Ok(handle)
    }

    fn share(&mut self, client: Client, handle: Handle, recipient: Client) -> Result<(), Error> {
        self.access(client, handle)?;
        self.owners
            .get_mut(&handle)
            .ok_or(Error::UnknownHandle)?
            .insert(recipient);
        Ok(())
    }

    fn read(&self, client: Client, handle: Handle) -> Result<&State, Error> {
        self.access(client, handle)?;
        self.backend.get(handle)
    }

    fn submit(&mut self, client: Client, handle: Handle) -> Result<Ticket, Error> {
        self.access(client, handle)?;
        let ticket = self.next_ticket;
        self.next_ticket = ticket.checked_add(1).ok_or(Error::Exhausted)?;
        self.pending.insert(ticket, (client, handle));
        Ok(ticket)
    }

    fn complete(&mut self, client: Client, ticket: Ticket, bytes: Vec<u8>) -> Result<(), Error> {
        let (owner, handle) = *self.pending.get(&ticket).ok_or(Error::UnknownTicket)?;
        if owner != client {
            return Err(Error::NotOwner);
        }
        self.access(client, handle)?;
        let state = self.backend.get_mut(handle)?;
        let fence = state.fence.checked_add(1).ok_or(Error::Exhausted)?;
        state.bytes = bytes;
        state.fence = fence;
        self.pending.remove(&ticket);
        Ok(())
    }

    fn close(&mut self, client: Client, handle: Handle) -> Result<(), Error> {
        self.access(client, handle)?;
        if self
            .pending
            .values()
            .any(|&(owner, h)| owner == client && h == handle)
        {
            return Err(Error::Busy);
        }
        let owners = self.owners.get_mut(&handle).ok_or(Error::UnknownHandle)?;
        owners.remove(&client);
        if owners.is_empty() {
            self.owners.remove(&handle);
            self.backend.remove(handle);
        }
        Ok(())
    }

    /// The serialized frontend has exclusive admission while staging.
    /// Keep the old backend intact until the staged model readbacks match.
    /// Only this final assignment makes the candidate visible. Errors before
    /// that point leave the old backend and its logical handles unchanged.
    fn switch(&mut self, generation: u64, fault: Fault) -> Result<(), Error> {
        if !self.pending.is_empty() {
            return Err(Error::Busy);
        }
        if generation <= self.backend.generation {
            return Err(Error::InvalidGeneration);
        }
        let mut staged = Backend::empty(generation);
        for &handle in self.owners.keys() {
            staged.bind(handle, self.backend.get(handle)?.clone())?;
        }
        match fault {
            Fault::None => {}
            Fault::Stage => return Err(Error::StageFailed),
            Fault::Corrupt => {
                let state = staged.slots.values_mut().next().ok_or(Error::StageFailed)?;
                state.bytes.push(0xff);
            }
            Fault::Lose => {
                let handle = staged
                    .bindings
                    .keys()
                    .next()
                    .copied()
                    .ok_or(Error::StageFailed)?;
                staged.remove(handle);
            }
        }
        if staged.bindings.len() != self.owners.len() || staged.slots.len() != self.owners.len() {
            return Err(Error::StateMismatch);
        }
        for &handle in self.owners.keys() {
            if staged.get(handle)? != self.backend.get(handle)? {
                return Err(Error::StateMismatch);
            }
        }
        self.backend = staged;
        Ok(())
    }
}

// Faults are local to the isolated model, not live injection hooks.
#[derive(Clone, Copy)]
enum Fault {
    None,
    Stage,
    Corrupt,
    Lose,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_handles_shared_state_and_fences_across_generations() {
        let mut f = Frontend::new();
        let h = f.create(1, vec![1, 2, 3]).unwrap();
        f.share(1, h, 2).unwrap();
        let t = f.submit(2, h).unwrap();
        f.complete(2, t, vec![4, 5, 6]).unwrap();
        let old_slot = f.backend.bindings[&h];
        let old_state = f.read(1, h).unwrap().clone();
        f.switch(2, Fault::None).unwrap();
        assert_ne!(old_slot, f.backend.bindings[&h]);
        assert_eq!(f.read(1, h), Ok(&old_state));
        assert_eq!(f.read(2, h), Ok(&old_state));
        assert_eq!(f.read(3, h), Err(Error::NotOwner));
        let t = f.submit(1, h).unwrap();
        f.complete(1, t, vec![7]).unwrap();
        assert_eq!(f.read(2, h).unwrap().fence, 2);
        f.switch(3, Fault::None).unwrap();
        assert_eq!(f.read(2, h).unwrap().bytes, vec![7]);
    }

    #[test]
    fn failed_staging_preserves_old_backend() {
        let mut f = Frontend::new();
        let h = f.create(1, vec![42]).unwrap();
        for (fault, error) in [
            (Fault::Stage, Error::StageFailed),
            (Fault::Corrupt, Error::StateMismatch),
            (Fault::Lose, Error::StateMismatch),
        ] {
            assert_eq!(f.switch(2, fault), Err(error));
            assert_eq!(f.backend.generation, 1);
            assert_eq!(f.read(1, h).unwrap().bytes, vec![42]);
        }
        f.switch(2, Fault::None).unwrap();
        assert_eq!(f.backend.generation, 2);
    }

    #[test]
    fn outstanding_work_refuses_switch_or_owner_close() {
        let mut f = Frontend::new();
        let h = f.create(1, vec![0]).unwrap();
        let t = f.submit(1, h).unwrap();
        assert_eq!(f.switch(2, Fault::None), Err(Error::Busy));
        assert_eq!(f.close(1, h), Err(Error::Busy));
        assert_eq!(f.complete(2, t, vec![9]), Err(Error::NotOwner));
        f.complete(1, t, vec![3]).unwrap();
        assert_eq!(f.complete(1, t, vec![9]), Err(Error::UnknownTicket));
        f.switch(2, Fault::None).unwrap();
        assert_eq!(f.read(1, h).unwrap().bytes, vec![3]);
    }

    #[test]
    fn close_and_recreate_never_reuse_client_handle() {
        let mut f = Frontend::new();
        let h = f.create(1, vec![0]).unwrap();
        f.share(1, h, 2).unwrap();
        f.close(1, h).unwrap();
        assert_eq!(f.read(1, h), Err(Error::NotOwner));
        assert!(f.read(2, h).is_ok());
        f.close(2, h).unwrap();
        assert_eq!(f.read(2, h), Err(Error::UnknownHandle));
        let other = f.create(2, vec![1]).unwrap();
        assert_ne!(h, other);
        f.switch(2, Fault::None).unwrap();
        assert_eq!(f.read(2, h), Err(Error::UnknownHandle));
        assert_eq!(f.read(2, other).unwrap().bytes, vec![1]);
    }

    #[test]
    fn empty_frontend_fault_never_commits() {
        let mut f = Frontend::new();
        for fault in [Fault::Stage, Fault::Corrupt, Fault::Lose] {
            assert_eq!(f.switch(2, fault), Err(Error::StageFailed));
            assert_eq!(f.backend.generation, 1);
        }
        f.switch(2, Fault::None).unwrap();
        assert_eq!(f.backend.generation, 2);
    }

    #[test]
    fn generation_and_slot_overflow_never_commit() {
        let mut f = Frontend::new();
        let h = f.create(1, vec![8]).unwrap();
        assert_eq!(f.switch(1, Fault::None), Err(Error::InvalidGeneration));
        assert_eq!(f.switch(u64::MAX, Fault::None), Err(Error::Exhausted));
        assert_eq!(f.backend.generation, 1);
        assert_eq!(f.read(1, h).unwrap().bytes, vec![8]);
    }
}
