//! The client's file: whether it may be read from the device, the lease on it, and where its blocks are.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::thread;
use std::time::Duration;

use crate::extents::{self, Segment};
use crate::{sys, Refusal};

/// Encrypted, verity (reading the device skips its check), data journalled (the newest data may still be in the
/// journal) and inline-data inodes, `FS_*_FL`. ext4 reports encrypted files' extents without any flag.
const UNREADABLE_INODE_FLAGS: u32 = 0x800 | 0x10_0000 | 0x4000 | 0x1000_0000;

/// The immutable flag stops everybody who opens the file for writing after it is set, and `check_settled` finds those
/// who are further. Between the two is an open that has passed the kernel's look at the flag and has not yet counted as a
/// writer: a few instructions. The lease holds that one up for this long at least.
const MIN_LEASE_BREAK_SECONDS: u64 = 45;

pub(crate) fn check_lease_break_time() -> Result<(), Refusal> {
    let path = "/proc/sys/fs/lease-break-time";
    let text = fs::read_to_string(path).map_err(Refusal::call(path))?;
    match text.trim().parse::<u64>() {
        Ok(seconds) if seconds >= MIN_LEASE_BREAK_SECONDS => Ok(()),
        _ => Err(Refusal::new(
            sys::EINVAL,
            format!(
                "{path} is {}, need at least {MIN_LEASE_BREAK_SECONDS}",
                text.trim()
            ),
        )),
    }
}

/// The served block device, as files on it name it.
pub(crate) struct Device {
    dev: u64,
    /// `/proc/fs/ext4/<name>/options`
    ext4_options: String,
}

impl Device {
    pub(crate) fn new(dev: u64) -> Result<Self, Refusal> {
        let link = format!("/sys/dev/block/{}:{}", sys::major(dev), sys::minor(dev));
        let target = fs::read_link(&link).map_err(Refusal::call(&link))?;
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Refusal::new(sys::EINVAL, format!("{link} names no device")))?;
        Ok(Self {
            dev,
            ext4_options: format!("/proc/fs/ext4/{name}/options"),
        })
    }

    /// Only ext4 in ordered mode: there, FIEMAP offsets are offsets in this device, and a mapped, written extent
    /// holds the file's data. (XFS realtime files, for one, name another device's offsets.)
    fn check_file_system(&self) -> Result<(), Refusal> {
        let options =
            fs::read_to_string(&self.ext4_options).map_err(Refusal::call(&self.ext4_options))?;
        if options.lines().any(|o| o == "data=ordered") {
            Ok(())
        } else {
            Err(Refusal::new(
                sys::EOPNOTSUPP,
                "ext4 is not mounted data=ordered",
            ))
        }
    }
}

/// The file, reopened, with a read lease (a delegation, see `sys::set_read_delegation`) that ends when this is dropped.
#[derive(Debug)]
pub(crate) struct LeasedFile {
    file: File,
}

impl LeasedFile {
    pub(crate) fn open(client: OwnedFd, device: &Device, user: u32) -> Result<Self, Refusal> {
        // Before anything that could block or have side effects: is it a file of the served file system?
        let client = File::from(client);
        let meta = client.metadata().map_err(Refusal::call("fstat"))?;
        if !meta.is_file() || meta.dev() != device.dev {
            return Err(Refusal::new(
                sys::EXDEV,
                "not a regular file on the served device",
            ));
        }
        // While we read, nobody can write to the file: only its owner, or root, may ask for that.
        if user != 0 && user != meta.uid() {
            return Err(Refusal::new(sys::EPERM, "the file belongs to another user"));
        }
        device.check_file_system()?;
        let mount = sys::mount_of(&client).map_err(Refusal::call("fstatfs"))?;
        if mount.read_only {
            return Err(Refusal::new(
                sys::EROFS,
                "cannot make a file on a read-only mount immutable",
            ));
        }
        Self::lease(&client)
    }

    fn lease(client: &File) -> Result<Self, Refusal> {
        // Our reopen below runs with our rights, and FIEMAP checks no mode, so check what the client's open got.
        let mode = sys::access_mode(client).map_err(Refusal::call("F_GETFL"))?;
        if mode != sys::O_RDONLY && mode != sys::O_RDWR {
            return Err(Refusal::new(sys::EACCES, "file is not open for reading"));
        }
        // O_NONBLOCK: do not wait for a write lease the client may hold.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(sys::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", client.as_raw_fd()))
            .map_err(Refusal::call("reopen file"))?;
        take_lease(&file).map_err(Refusal::call("read lease (is the file open for writing?)"))?;
        Ok(Self { file })
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// False once a writer or truncate waits for the lease. It cannot come back.
    pub(crate) fn lease_held(&self) -> bool {
        sys::read_delegation_held(&self.file)
    }

    /// To be called once the file is immutable: finds those whom the flag came too late for, and only now looks at what
    /// they may have changed. `end` is where the range to read ends, `None` if beyond any file.
    pub(crate) fn check_settled(&self, end: Option<u64>) -> Result<(), Refusal> {
        // Taking the lease again fails if the file is open for writing, also if that open still waits for the lease.
        take_lease(&self.file).map_err(Refusal::call("a writer came first"))?;
        let flags = sys::inode_flags(&self.file).map_err(Refusal::call("FS_IOC_GETFLAGS"))?;
        if flags & UNREADABLE_INODE_FLAGS != 0 {
            return Err(Refusal::new(
                sys::EOPNOTSUPP,
                format!("inode flags {flags:#x}"),
            ));
        }
        let meta = self.file.metadata().map_err(Refusal::call("fstat"))?;
        // A deleted file loses its blocks when it is closed for the last time, immutable or not.
        if meta.nlink() == 0 {
            return Err(Refusal::new(sys::ESTALE, "the file is deleted"));
        }
        // Bytes past the end of the file in its last block are not the file's data.
        if end.is_none_or(|end| end > meta.len()) {
            return Err(Refusal::new(
                sys::EINVAL,
                "range is outside the file's whole blocks",
            ));
        }
        Ok(())
    }

    /// The reads that bring `[file_off, file_off + len)` to `buf_off`.
    pub(crate) fn segments(
        &self,
        file_off: u64,
        buf_off: u64,
        len: u64,
    ) -> Result<Vec<Segment>, Refusal> {
        let end = file_off + len;
        let mut segments = Vec::new();
        let mut pos = file_off;
        while pos < end {
            let extents =
                sys::fiemap(&self.file, pos, end - pos).map_err(Refusal::call("FIEMAP"))?;
            if extents.is_empty() {
                return Err(Refusal::new(sys::EOPNOTSUPP, format!("hole at {pos}")));
            }
            for extent in &extents {
                if pos == end {
                    break;
                }
                pos = extents::push(&mut segments, extent, pos, end, buf_off + (pos - file_off))
                    .map_err(|why| Refusal::new(sys::EOPNOTSUPP, why))?;
            }
        }
        if !self.lease_held() {
            return Err(Refusal::new(sys::EAGAIN, "a writer wants the file"));
        }
        Ok(segments)
    }
}

/// EAGAIN means a writer has the file open, or somebody holds the inode's lock right now, such as another broker in
/// FIEMAP. The second is over in a moment.
fn take_lease(file: &File) -> io::Result<()> {
    for _ in 0..20 {
        match sys::set_read_delegation(file) {
            Err(e) if e.raw_os_error() == Some(sys::EAGAIN) => {
                thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
    sys::set_read_delegation(file)
}

#[cfg(test)]
pub(crate) fn delegations_supported(file: &File) -> bool {
    sys::ignore_lease_signal();
    match take_lease(file) {
        Ok(()) => {
            sys::drop_delegation(file).unwrap();
            true
        }
        Err(e) if matches!(e.raw_os_error(), Some(sys::EINVAL | sys::EOPNOTSUPP)) => false,
        Err(e) => panic!("delegation probe: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::path::PathBuf;

    /// A file of ours (a lease needs the owner or CAP_LEASE) in a new directory that is removed at the end of the test.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("p2p-broker-{}-{name}", std::process::id()));
            // Fails if anything has that name, a symlink included.
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let path = dir.join("file");
            fs::write(&path, vec![7u8; 8192]).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn try_write(path: &PathBuf) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .custom_flags(sys::O_NONBLOCK)
            .open(path)
    }

    #[test]
    fn refuses_a_hole_in_the_requested_range() {
        let temp = TempFile::new("hole");
        File::create(&temp.0).unwrap().set_len(8192).unwrap();
        let client = File::open(&temp.0).unwrap();
        if !delegations_supported(&client) {
            return;
        }
        if sys::fiemap(&client, 0, 8192).is_err_and(|e| e.raw_os_error() == Some(sys::EOPNOTSUPP)) {
            return; // tmpfs
        }
        let leased = LeasedFile::lease(&client).unwrap();
        let refusal = leased.segments(0, 0, 8192).unwrap_err();
        assert_eq!(refusal.errno, sys::EOPNOTSUPP);
        assert_eq!(refusal.why, "hole at 0");
    }

    #[test]
    fn client_cannot_drop_the_lease_and_a_writer_breaks_it() {
        let temp = TempFile::new("lease");
        if !delegations_supported(&File::open(&temp.0).unwrap()) {
            return;
        }
        let client = File::open(&temp.0).unwrap();
        let leased = LeasedFile::lease(&client).unwrap();
        assert!(sys::drop_delegation(&client).is_err());
        assert!(leased.lease_held());

        assert_eq!(
            try_write(&temp.0).unwrap_err().raw_os_error(),
            Some(sys::EAGAIN)
        );
        assert!(!leased.lease_held());
        drop(leased);
        try_write(&temp.0).unwrap();
    }

    /// It is not an open for writing, but frees the blocks.
    #[test]
    fn read_only_open_with_truncate_breaks_the_lease() {
        let temp = TempFile::new("truncate");
        if !delegations_supported(&File::open(&temp.0).unwrap()) {
            return;
        }
        let leased = LeasedFile::lease(&File::open(&temp.0).unwrap()).unwrap();
        let truncated = OpenOptions::new()
            .read(true)
            .custom_flags(sys::O_TRUNC | sys::O_NONBLOCK)
            .open(&temp.0);
        assert_eq!(truncated.unwrap_err().raw_os_error(), Some(sys::EAGAIN));
        assert!(!leased.lease_held());
        assert_eq!(fs::metadata(&temp.0).unwrap().len(), 8192);
    }

    #[test]
    fn refuses_files_open_for_writing_or_not_readable() {
        let temp = TempFile::new("modes");
        if !delegations_supported(&File::open(&temp.0).unwrap()) {
            return;
        }
        let write_only = try_write(&temp.0).unwrap();
        assert_eq!(
            LeasedFile::lease(&write_only).unwrap_err().errno,
            sys::EACCES
        );
        let reader = File::open(&temp.0).unwrap();
        assert_eq!(LeasedFile::lease(&reader).unwrap_err().errno, sys::EAGAIN);
    }

    #[test]
    fn refuses_files_of_another_file_system() {
        let temp = TempFile::new("dev");
        let device = Device {
            dev: u64::MAX,
            ext4_options: String::new(),
        };
        let fd = File::open(&temp.0).unwrap().into();
        assert_eq!(
            LeasedFile::open(fd, &device, 0).unwrap_err().errno,
            sys::EXDEV
        );
    }

    #[test]
    fn refuses_files_of_another_user() {
        let temp = TempFile::new("owner");
        let meta = fs::metadata(&temp.0).unwrap();
        let device = Device {
            dev: meta.dev(),
            ext4_options: "/nonexistent".into(),
        };
        let open = |user| {
            let fd = File::open(&temp.0).unwrap().into();
            LeasedFile::open(fd, &device, user).unwrap_err().errno
        };
        assert_eq!(open(meta.uid() + 1), sys::EPERM);
        // The owner and root get as far as the next check.
        assert_eq!([open(meta.uid()), open(0)], [sys::ENOENT; 2]);
    }

    #[test]
    fn finds_writers_and_what_they_changed() {
        let temp = TempFile::new("settled");
        if !delegations_supported(&File::open(&temp.0).unwrap()) {
            return;
        }
        let leased = LeasedFile::lease(&File::open(&temp.0).unwrap()).unwrap();
        leased.check_settled(Some(8192)).unwrap();
        thread::scope(|scope| {
            // Waits for the lease.
            let writer = scope.spawn(|| OpenOptions::new().write(true).open(&temp.0));
            while leased.lease_held() {
                thread::yield_now();
            }
            let errno = leased
                .check_settled(Some(8192))
                .map_err(|refusal| refusal.errno);
            drop(leased);
            writer.join().unwrap().unwrap();
            assert_eq!(errno, Err(sys::EAGAIN));
        });

        // Only whole blocks inside the file.
        let leased = LeasedFile::lease(&File::open(&temp.0).unwrap()).unwrap();
        for end in [None, Some(8193)] {
            assert_eq!(leased.check_settled(end).unwrap_err().errno, sys::EINVAL);
        }
        drop(leased);

        let client = File::open(&temp.0).unwrap();
        fs::remove_file(&temp.0).unwrap();
        let leased = LeasedFile::lease(&client).unwrap();
        assert_eq!(
            leased.check_settled(Some(8192)).unwrap_err().errno,
            sys::ESTALE
        );
    }

    /// Run as root with TEST_RO_FS a file on an ext4 that is mounted read-only, and TEST_RO_MOUNT a file on a read-only
    /// bind mount of a writable ext4.
    #[test]
    #[ignore = "needs root and mounts"]
    fn refuses_read_only_file_systems_and_mounts() {
        let open = |name| {
            let file = File::open(std::env::var_os(name).unwrap()).unwrap();
            let device = Device::new(file.metadata().unwrap().dev())?;
            LeasedFile::open(file.into(), &device, 0).map(drop)
        };
        assert_eq!(open("TEST_RO_FS").unwrap_err().errno, sys::EROFS);
        assert_eq!(open("TEST_RO_MOUNT").unwrap_err().errno, sys::EROFS);
    }
}
