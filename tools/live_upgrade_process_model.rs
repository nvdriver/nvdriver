//! Disposable host-only process model. No GPU, device fd, kernel code or
//! production upgrade interface. One client, one logical buffer, serial RPC.
//! Two separately compiled worker implementations share protocol version 1.
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROTOCOL: u64 = 1;
const IMPL: u64 = if cfg!(backend_v2) { 2 } else { 1 };
const TIMEOUT: Duration = Duration::from_secs(2);
const OK: u64 = 0;
const REJECTED: u64 = 1;
const ACTIVE_FAILED: u64 = 2;
const HANDLE: u64 = 1;

type Request = [u64; 4];
type Reply = [u64; 5];
type State = (u64, u64);

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid model protocol or state",
    )
}

fn send<const N: usize>(out: &mut impl Write, packet: [u64; N]) -> io::Result<()> {
    for value in packet {
        out.write_all(&value.to_le_bytes())?;
    }
    out.flush()
}

fn receive<const N: usize>(input: &mut impl Read) -> io::Result<Option<[u64; N]>> {
    let mut result = [0; N];
    for (index, value) in result.iter_mut().enumerate() {
        let mut bytes = [0; 8];
        if index == 0 {
            match input.read(&mut bytes[..1])? {
                0 => return Ok(None),
                1 => input.read_exact(&mut bytes[1..])?,
                _ => unreachable!(),
            }
        } else {
            input.read_exact(&mut bytes)?;
        }
        *value = u64::from_le_bytes(bytes);
    }
    Ok(Some(result))
}

// The worker executable variants deliberately store the same logical state
// in different representations. A generation number alone is not a code swap.
struct Buffer {
    encoded: u64,
    sequence: u64,
}
impl Buffer {
    fn state(&self) -> State {
        (
            if IMPL == 2 {
                !self.encoded
            } else {
                self.encoded
            },
            self.sequence,
        )
    }
    fn restore(&mut self, (value, sequence): State) {
        self.encoded = if IMPL == 2 { !value } else { value };
        self.sequence = sequence;
    }
}

fn worker(fault: u64) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut buffer = Buffer {
        encoded: 0,
        sequence: 0,
    };
    buffer.restore((0, 0));
    while let Some([op, x, y, reserved]) = receive::<4>(&mut input)? {
        if reserved != 0 {
            return Err(invalid());
        }
        match op {
            0 if x == 0 && y == 0 => {
                send(
                    &mut output,
                    [OK, if fault == 4 { 99 } else { PROTOCOL }, IMPL, 0],
                )?;
                continue;
            }
            1 if x == 0 && y == 0 => {}
            2 => {
                if fault == 1 {
                    return Ok(());
                } // candidate exits before acknowledgement
                if fault == 3 {
                    std::thread::sleep(Duration::from_secs(10));
                }
                buffer.restore((if fault == 2 { x ^ 1 } else { x }, y));
            }
            3 if y == 0 => {
                let seq = buffer.sequence.checked_add(1).ok_or_else(invalid)?;
                buffer.restore((x, seq));
            }
            4 if x == 0 && y == 0 => return Ok(()), // fixture-only active failure
            _ => return Err(invalid()),
        }
        let (value, seq) = buffer.state();
        send(&mut output, [OK, PROTOCOL, value, seq])?;
    }
    Ok(())
}

struct Backend {
    child: Child,
    socket: UnixStream,
    implementation: u64,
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
        let mut result = Self {
            child,
            socket,
            implementation,
        };
        if result.rpc([0, 0, 0, 0])? != [OK, PROTOCOL, implementation, 0] {
            return Err(invalid());
        }
        Ok(result)
    }

    fn rpc(&mut self, request: Request) -> io::Result<Request> {
        // Fixed-size private socket frames and bounded reply deadline.
        send(&mut self.socket, request)?;
        let deadline = Instant::now() + TIMEOUT;
        let mut bytes = [0; 32];
        let mut used = 0;
        while used < bytes.len() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "backend reply deadline"))?;
            self.socket
                .set_read_timeout(Some(remaining.max(Duration::from_micros(1))))?;
            let n = self.socket.read(&mut bytes[used..])?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            used += n;
        }
        let mut result = [0; 4];
        for (value, chunk) in result.iter_mut().zip(bytes.chunks_exact(8)) {
            *value = u64::from_le_bytes(chunk.try_into().map_err(|_| invalid())?);
        }
        Ok(result)
    }

    fn state_rpc(&mut self, request: Request) -> io::Result<State> {
        let [status, version, value, seq] = self.rpc(request)?;
        if status != OK || version != PROTOCOL {
            return Err(invalid());
        }
        Ok((value, seq))
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        // Only the directly spawned disposable worker; never a system process.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Frontend {
    backend: Backend,
    candidate: PathBuf,
    poisoned: bool,
}

impl Frontend {
    fn reply(&self, status: u64, (value, seq): State) -> Reply {
        [
            status,
            self.backend.implementation,
            u64::from(self.backend.child.id()),
            value,
            seq,
        ]
    }

    fn dispatch(&mut self, [op, handle, value, fault]: Request) -> Reply {
        if self.poisoned {
            return self.reply(ACTIVE_FAILED, (0, 0));
        }
        if op == 3 {
            if handle != 2 || value != 0 || fault > 5 || self.backend.implementation != 1 {
                return self.reply(REJECTED, (0, 0));
            }
            // No external changes during staging. The old worker is retained
            // until a new independent process has restored and read back state.
            let old = match self.backend.state_rpc([1, 0, 0, 0]) {
                Ok(state) => state,
                Err(_) => {
                    self.poisoned = true;
                    return self.reply(ACTIVE_FAILED, (0, 0));
                }
            };
            let staged = (|| -> io::Result<Backend> {
                // Fault 5 belongs only to this disposable frontend fixture.
                // Simulate loss of the old worker after its snapshot.
                if fault == 5 {
                    self.backend.child.kill()?;
                    self.backend.child.wait()?;
                }
                let mut candidate =
                    Backend::spawn(&self.candidate, 2, if fault == 5 { 0 } else { fault })?;
                if candidate.state_rpc([2, old.0, old.1, 0])? != old
                    || candidate.state_rpc([1, 0, 0, 0])? != old
                    || candidate.child.try_wait()?.is_some()
                {
                    return Err(invalid());
                }
                Ok(candidate)
            })();
            // Even on a rejected candidate, don't claim that the original
            // is intact if its last observed state is no longer available.
            // This is a readback at the boundary, not an atomic liveness proof.
            if self.backend.state_rpc([1, 0, 0, 0]).ok() != Some(old) {
                self.poisoned = true;
                return self.reply(ACTIVE_FAILED, (0, 0));
            }
            match staged {
                Ok(candidate) => {
                    // Serialized frontend ownership: no client RPC can race
                    // the commit. Drop reaps the previous worker.
                    self.backend = candidate;
                    return self.reply(OK, old);
                }
                Err(_) => return self.reply(REJECTED, old),
            }
        }
        if handle != HANDLE || fault != 0 || (op != 2 && value != 0) {
            return self.reply(REJECTED, (0, 0));
        }
        let request = match op {
            1 => [1, 0, 0, 0],
            2 => [3, value, 0, 0],
            5 => [4, 0, 0, 0], // fixture-only worker failure
            _ => return self.reply(REJECTED, (0, 0)),
        };
        match self.backend.state_rpc(request) {
            Ok(state) => self.reply(OK, state),
            Err(_) => {
                // Unknown outcome: never replay a mutation or claim that an
                // old, retired backend contains current state.
                self.poisoned = true;
                self.reply(ACTIVE_FAILED, (0, 0))
            }
        }
    }
}

fn frontend(old: &Path, candidate: PathBuf) -> io::Result<()> {
    let backend = Backend::spawn(old, 1, 0)?;
    let mut model = Frontend {
        backend,
        candidate,
        poisoned: false,
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    // Persistent client pipes stay open throughout backend replacement.
    while let Some(request) = receive::<4>(&mut input)? {
        send(&mut output, model.dispatch(request))?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    match args.as_slice() {
        [_, mode, fault] if mode == "--worker" => {
            let fault = fault
                .to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n <= 4)
                .ok_or_else(invalid)?;
            worker(fault)
        }
        [_, mode, old, new] if mode == "--frontend" => frontend(Path::new(old), PathBuf::from(new)),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
#[path = "live_upgrade_multi_client.rs"]
mod multi_client;
