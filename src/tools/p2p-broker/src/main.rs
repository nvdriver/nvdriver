//! NVMe -> VRAM peer-to-peer reads for unprivileged clients.
//!
//! Linux 7.4 can DMA from an NVMe drive into a dma-buf only through the raw block device, which needs root. This
//! helper owns that device. A client passes it (over a Unix seqpacket socket, `tools/p2p_broker_client.h`) a dma-buf
//! of its video memory and files of its own user that it has opened itself: opening the file is the permission check.
//! The helper looks up where a file's blocks are (FIEMAP, metadata only) and has the drive DMA them into the dma-buf.
//! File data never passes through this process, and the block device fd never leaves it.
//!
//! One process serves one connection, which is its stdin (systemd `Accept=yes`, see `systemd/`).
//! To install: the binary to /usr/local/sbin, the units to /etc/systemd/system, `P2P_BROKER_DEVICE=/dev/disk/by-uuid/<uuid>`
//! to /etc/default/p2p-broker, then `systemctl enable --now p2p-broker.socket`.
//! To remove it, or to serve another device: `systemctl disable --now p2p-broker.socket`, stop `p2p-broker@*.service`,
//! then `systemctl start p2p-broker-cleanup.service`: once that succeeds, every file with a marker is cleared. Only
//! then remove or change the files.
//!
//! What keeps a client from reading someone else's blocks:
//! - its fd must be open for reading, on the file system that lives directly on our block device;
//! - the file is made immutable (as `chattr +i` does) before its blocks are looked up, and stays so until the last read
//!   has landed, whatever becomes of this process or the drive (`immutable.rs`). So nobody can free or move the blocks;
//! - the file belongs to the client's user. That is not about reading: nobody can write to an immutable file, and a client
//!   must not do that to the files of others by reading them all the time;
//! - a read lease, taken before that, shows that nobody has the file open for writing;
//! - the lease is on our own open of the file. A lease belongs to the open file description, which a passed fd shares
//!   with the client: the client could drop a lease taken on that one;
//! - extents and files whose on-disk bytes are not the file's data are refused.
//!
//! Every refusal is a `-errno` reply; the client then reads the file the normal way.

mod extents;
mod file;
mod immutable;
mod ring;
mod socket;
mod sys;

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::process::ExitCode;

use extents::BLOCK;
use file::{Device, LeasedFile};
use ring::Ring;
use socket::{Op, Request};

/// A failed request: the errno the client gets and the reason for the journal.
#[derive(Debug)]
struct Refusal {
    errno: i32,
    why: String,
}

impl Refusal {
    fn new(errno: i32, why: impl Into<String>) -> Self {
        Self {
            errno,
            why: why.into(),
        }
    }

    /// For `map_err`: names the call that failed.
    fn call(what: &str) -> impl FnOnce(io::Error) -> Self + '_ {
        move |e| Self::new(e.raw_os_error().unwrap_or(sys::EIO), format!("{what}: {e}"))
    }
}

struct Broker {
    /// The user the client runs as.
    client: u32,
    device: Device,
    ring: Ring,
    /// Size of the registered dma-buf, which bounds a request. The kernel refuses more than 4 GiB.
    buffer: Option<u64>,
}

impl Broker {
    fn open(path: &str, client: u32) -> Result<Self, Refusal> {
        let raw = OpenOptions::new()
            .read(true)
            .custom_flags(sys::O_DIRECT)
            .open(path)
            .map_err(Refusal::call(path))?;
        let meta = raw.metadata().map_err(Refusal::call("fstat device"))?;
        if !meta.file_type().is_block_device() {
            return Err(Refusal::new(
                sys::EINVAL,
                format!("{path} is not a block device"),
            ));
        }
        let ring = Ring::new(raw).map_err(Refusal::call("io_uring setup"))?;
        Ok(Self {
            client,
            device: Device::new(meta.rdev())?,
            ring,
            buffer: None,
        })
    }

    fn handle(&mut self, request: Request, fd: OwnedFd) -> Result<(), Refusal> {
        match request.op {
            Op::SetBuffer => self.set_buffer(fd),
            Op::Read => self.read(&request, fd),
        }
    }

    fn set_buffer(&mut self, fd: OwnedFd) -> Result<(), Refusal> {
        // The kernel does not check the fd's mode here, and we are about to write to the buffer.
        if sys::access_mode(&fd).map_err(Refusal::call("F_GETFL"))? != sys::O_RDWR {
            return Err(Refusal::new(sys::EACCES, "dma-buf is not open for writing"));
        }
        self.ring
            .register_dmabuf(&fd)
            .map_err(Refusal::call("register dma-buf"))?;
        self.buffer = None;
        let size = File::from(fd)
            .seek(SeekFrom::End(0))
            .map_err(Refusal::call("dma-buf size"))?;
        self.buffer = Some(size);
        Ok(())
    }

    fn read(&mut self, request: &Request, fd: OwnedFd) -> Result<(), Refusal> {
        let buffer = self
            .buffer
            .ok_or_else(|| Refusal::new(sys::EINVAL, "read before a buffer was set"))?;
        let &Request {
            file_off,
            buf_off,
            len,
            ..
        } = request;
        if len == 0 || (file_off | buf_off | len) % BLOCK != 0 {
            return Err(Refusal::new(sys::EINVAL, "range is not 4 KiB aligned"));
        }
        if buf_off.checked_add(len).is_none_or(|end| end > buffer) {
            return Err(Refusal::new(sys::EINVAL, "range is outside the dma-buf"));
        }

        let file = LeasedFile::open(fd, &self.device, self.client)?;
        immutable::protect(file.file(), self.ring.device())
            .map_err(Refusal::call("make the file immutable"))?;
        let result = self.read_protected(&file, file_off, buf_off, len);
        if let Err(e) = immutable::release(file.file(), self.ring.device()) {
            // Exiting starts the cleanup service, which tries again.
            eprintln!("cannot undo the immutable flag: {e}");
            std::process::exit(1);
        }
        result
    }

    fn read_protected(
        &self,
        file: &LeasedFile,
        file_off: u64,
        buf_off: u64,
        len: u64,
    ) -> Result<(), Refusal> {
        file.check_settled(file_off.checked_add(len))?;
        let segments = file.segments(file_off, buf_off, len)?;
        self.ring.read_all(&segments, || file.lease_held())?;
        if file.segments(file_off, buf_off, len)? != segments {
            return Err(Refusal::new(
                sys::ESTALE,
                "the file's blocks moved during the read",
            ));
        }
        Ok(())
    }
}

fn serve(device: &str) -> Result<(), Refusal> {
    file::check_lease_break_time()?;
    sys::ignore_lease_signal();
    let connection = socket::Connection::from_stdin().map_err(Refusal::call("stdin"))?;
    let client = connection
        .peer_uid()
        .map_err(Refusal::call("SO_PEERCRED"))?;
    let mut broker = Broker::open(device, client)?;
    while let Some(message) = connection.receive().map_err(Refusal::call("recvmsg"))? {
        let result = message.and_then(|(request, fd)| broker.handle(request, fd));
        let status = match result {
            Ok(()) => 0,
            Err(refusal) => {
                eprintln!("refused: {} (errno {})", refusal.why, refusal.errno);
                -refusal.errno
            }
        };
        connection.reply(status).map_err(Refusal::call("send"))?;
    }
    Ok(())
}

/// `--cleanup`: after a broker was killed, and when the socket is started (that is, after a reboot).
fn cleanup(path: &str) -> Result<(), Refusal> {
    let device = File::open(path).map_err(Refusal::call(path))?;
    let dev = device.metadata().map_err(Refusal::call("fstat"))?.rdev();
    match immutable::cleanup(&device, dev).map_err(Refusal::call("cleanup"))? {
        true => Ok(()),
        false => Err(Refusal::new(
            sys::EIO,
            "some files are still immutable or have a marker",
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["--cleanup", device] => cleanup(device),
        [device] => serve(device),
        _ => {
            eprintln!(
                "usage: p2p-broker <block device>   (stdin: a connected SOCK_SEQPACKET socket)"
            );
            eprintln!("       p2p-broker --cleanup <block device>");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(refusal) => {
            eprintln!("p2p-broker: {}", refusal.why);
            ExitCode::FAILURE
        }
    }
}
