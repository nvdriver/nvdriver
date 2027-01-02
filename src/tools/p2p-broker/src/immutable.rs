//! Keeps a file's blocks where they are while the drive reads them: the file is immutable from before the first read
//! until after the last one.
//!
//! A read that the drive has cannot be cancelled, and a drive can hang for any length of time. A lease does not outlast
//! that, because the kernel takes a contested one away after a while. The flag has no timeout, and it outlives this
//! process. Under it nobody can write, truncate or delete the file, or open it for writing, which swapping its blocks
//! into another file (`EXT4_IOC_MOVE_EXT`) takes.
//!
//! Not covered: an administrator who clears the flag while the drive hangs, and the open described at
//! `MIN_LEASE_BREAK_SECONDS`, if the drive also hangs for longer than that.
//!
//! The flag is on disk. So that `cleanup` can clear what a killed broker or a power cut left behind, each file has a
//! marker in the state directory. The marker is on disk before the flag is set for the first time, and goes only after
//! the flag is gone from the disk. That takes a few milliseconds, so it is not done for each request: between requests
//! the marker stays, and the cleanup after the connection removes it. Its content says whose the flag is. While a broker
//! has set it, the marker says `OURS`. Once our flag is cleared and that is on disk, it says `CLEARED`: a flag seen then
//! is the administrator's, whatever boot it is. Any other content, a damaged one included, counts as ours, because a
//! power cut can bring our flag back.
//! That leaves three cases in which an administrator's `chattr +i` is undone: during a read, when the flag is set already;
//! if a broker or the machine died and the cleanup has not run yet; and if a power cut loses the `CLEARED` record after
//! the flag was cleared, so the marker reads `OURS` again.
//!
//! How `cleanup` knows that a dead broker's reads are over: the broker locks a byte of its open block device, at the
//! file's inode number. Such a lock lasts as long as the open file description. io_uring takes a reference to
//! that for each read (`io_file_get_normal`) and drops it only after the device has completed the read, whether or not
//! the process still exists.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::sys::{self, FileHandle};

const IMMUTABLE: u32 = 0x10;

/// A marker's content: `OURS` or `CLEARED`. One length, so that a change overwrites it in place.
type Content = [u8; 36];
const OURS: Content = [b'-'; 36];
const CLEARED: Content = [b'+'; 36];

/// How long a request waits for a file's lock. Others hold it for microseconds, or milliseconds if they sync a marker,
/// unless the drive hangs.
const LOCK_PATIENCE: Duration = Duration::from_secs(1);

fn state_directory() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY")
        .map_or_else(|| PathBuf::from("/var/lib/p2p-broker"), PathBuf::from)
}

fn markers() -> PathBuf {
    state_directory().join("markers")
}

/// Held while the flag, the marker and the device lock of one file change together. Each file has its own: setting the
/// flag can wait for other I/O on the file, and that must not keep other files unprotected, nor those on another drive.
struct FileLock(#[expect(dead_code, reason = "closing it releases the lock")] File);

impl FileLock {
    /// Gives up with EAGAIN after `LOCK_PATIENCE`.
    fn soon(dev: u64, inode: u64) -> io::Result<Self> {
        let start = Instant::now();
        loop {
            match Self::new(dev, inode) {
                Err(e)
                    if e.raw_os_error() == Some(sys::EAGAIN) && start.elapsed() < LOCK_PATIENCE =>
                {
                    thread::sleep(Duration::from_millis(1));
                }
                result => return result,
            }
        }
    }

    /// Fails with EAGAIN if somebody else has the lock.
    fn new(dev: u64, inode: u64) -> io::Result<Self> {
        let locks = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(state_directory().join(format!("lock-{dev:x}")))?;
        sys::lock_byte_exclusive(&locks, inode)?;
        Ok(Self(locks))
    }
}

fn marker_of(file: &File) -> io::Result<PathBuf> {
    let id = FileId {
        fs: sys::mount_of(file)?.fs_id,
        inode: file.metadata()?.ino(),
        handle: FileHandle::of(file)?,
    };
    Ok(markers().join(id.marker_name()))
}

/// Finds a file again without its path.
struct FileId {
    fs: u64,
    inode: u64,
    handle: FileHandle,
}

impl FileId {
    /// The name says it all, so that a marker cannot be half written.
    fn marker_name(&self) -> String {
        let hex: String = self
            .handle
            .bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let kind = self.handle.kind();
        format!("{:x}-{}-{kind}-{hex}", self.fs, self.inode)
    }

    fn parse(name: &str) -> Option<Self> {
        let mut parts = name.split('-');
        let mut next = || parts.next();
        let (fs, inode, kind, hex) = (next()?, next()?, next()?, next()?);
        let (pairs, []) = hex.as_bytes().as_chunks::<2>() else {
            return None;
        };
        let bytes = pairs
            .iter()
            .map(|pair| u8::from_str_radix(str::from_utf8(pair).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        let id = Self {
            fs: u64::from_str_radix(fs, 16).ok()?,
            inode: inode.parse().ok()?,
            handle: FileHandle::new(kind.parse().ok()?, &bytes)?,
        };
        // Only the one spelling that leads back to the marker.
        (id.marker_name() == name).then_some(id)
    }
}

/// Whether the file's immutable flag, if it is set, comes from a broker. False without a marker or with `CLEARED`.
fn is_ours(marker: &Path) -> io::Result<bool> {
    match fs::read(marker) {
        // Also if a power cut has damaged the content.
        Ok(content) => Ok(content != CLEARED),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Writes the marker's content and waits until it is on disk.
fn set_content(marker: &Path, content: &Content) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(marker)?;
    file.write_all_at(content, 0)?;
    file.sync_all()
}

/// Makes sure that the marker exists, also after a power cut.
fn create_marker(marker: &Path) -> io::Result<()> {
    // It gets its content only when it is safely on disk: we may be killed in between.
    if fs::metadata(marker).is_ok_and(|meta| meta.len() == OURS.len() as u64) {
        return Ok(());
    }
    fs::create_dir_all(markers())?;
    let mut file = File::create(marker)?;
    file.sync_all()?;
    sync_directory(&markers())?;
    sync_directory(&state_directory())?;
    file.write_all(&OURS)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Makes `file` immutable for reads of it on `device`, until `release`. After an error the caller must not read; if the flag could
/// not be cleared again either, the marker leaves it to the cleanup.
pub(crate) fn protect(file: &File, device: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    let (dev, inode) = (meta.dev(), meta.ino());
    // Before the file's lock: whoever clears the flag has that lock, and then looks at this one.
    sys::lock_byte(device, inode)?;
    let result = FileLock::soon(dev, inode).and_then(|_lock| set_flag(file));
    if result.is_err() {
        // Not just the unlock: the last reader may have left the flag to us because of our lock.
        release(file, device)?;
    }
    result
}

/// The caller has the file's lock.
fn set_flag(file: &File) -> io::Result<()> {
    let flags = sys::inode_flags(file)?;
    if flags & IMMUTABLE != 0 {
        // Another broker's, whose `release` sees our reads, or the administrator's.
        return Ok(());
    }
    let marker = marker_of(file)?;
    create_marker(&marker)?;
    set_content(&marker, &OURS)?;
    sys::set_inode_flags(file, flags | IMMUTABLE).inspect_err(|_| {
        // It may have failed after setting the flag.
        let _ = clear_flag(file, &marker);
    })
}

/// Undoes `protect` once the reads on `device` are over, no matter which broker set the flag, unless another one still
/// has reads.
pub(crate) fn release(file: &File, device: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    let (dev, inode) = (meta.dev(), meta.ino());
    sys::unlock_byte(device, inode)?;
    let _lock = match FileLock::soon(dev, inode) {
        Err(e) if e.raw_os_error() == Some(sys::EAGAIN) => {
            eprintln!("inode {inode} is busy: leaving its immutable flag to the cleanup service");
            return Ok(());
        }
        lock => lock?,
    };
    let marker = marker_of(file)?;
    if !is_ours(&marker)? || sys::byte_is_locked(device, inode)? {
        return Ok(());
    }
    clear_flag(file, &marker)
}

/// Clears our flag and records that only once the clear is on disk, so `CLEARED` never sits beside a flag of ours.
fn clear_flag(file: &File, marker: &Path) -> io::Result<()> {
    clear(file)?;
    file.sync_all()?;
    set_content(marker, &CLEARED)
}

/// Like chattr, this reads all flags and writes them back; the kernel has no call that changes only one.
fn clear(file: &File) -> io::Result<()> {
    sys::set_inode_flags(file, sys::inode_flags(file)? & !IMMUTABLE)
}

/// Removes the marker of a file whose flag is not ours any more. Without the sync, a power cut could bring back the flag,
/// but not the marker.
fn forget(file: &File, marker: &Path) -> io::Result<()> {
    file.sync_all()?;
    fs::remove_file(marker)?;
    sync_removals()
}

/// Else a power cut brings markers back, and a later cleanup would clear flags that the administrator has set since.
fn sync_removals() -> io::Result<()> {
    match sync_directory(&markers()) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Clears the flags that brokers left behind and removes the markers, each as soon as the reads of its file are over. `dev` is the device number
/// of the file system on `device`. Returns false if some could not be cleared.
pub(crate) fn cleanup(device: &File, dev: u64) -> io::Result<bool> {
    let mut failed = HashSet::new();
    loop {
        // Read again after each pass: more markers may have come.
        let mut names = marker_names()?;
        names.retain(|name| !failed.contains(name));
        if names.is_empty() {
            // Also if there was nothing to do: whoever removed the last marker may not have got to this.
            sync_removals()?;
            return Ok(failed.is_empty());
        }
        let mut waiting = false;
        for name in names {
            let result = match FileId::parse(&name) {
                Some(id) => cleanup_one(device, dev, &id),
                None => Err(io::Error::from_raw_os_error(sys::EINVAL)),
            };
            match result {
                Ok(done) => waiting |= !done,
                Err(e) => {
                    eprintln!("marker {name}: {e}");
                    failed.insert(name);
                }
            }
        }
        if waiting {
            thread::sleep(Duration::from_secs(1));
        }
    }
}

fn marker_names() -> io::Result<Vec<String>> {
    match fs::read_dir(markers()) {
        Ok(entries) => entries
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Returns false while reads are in flight or somebody else has the file's lock.
fn cleanup_one(device: &File, dev: u64, id: &FileId) -> io::Result<bool> {
    // The device may have been changed in the configuration: its locks and handles would mean other files.
    let mount = open_mount(dev)?;
    if sys::mount_of(&mount)?.fs_id != id.fs {
        return Err(io::Error::other("from another file system"));
    }
    if sys::byte_is_locked(device, id.inode)? {
        return Ok(false);
    }
    let _lock = match FileLock::new(dev, id.inode) {
        // Whoever has it may hang with the drive. The other files must not wait for that.
        Err(e) if e.raw_os_error() == Some(sys::EAGAIN) => return Ok(false),
        lock => lock?,
    };
    let marker = markers().join(id.marker_name());
    if !marker.try_exists()? {
        return Ok(true);
    }
    if sys::byte_is_locked(device, id.inode)? {
        return Ok(false);
    }
    match id.handle.open(&mount) {
        // One after the other: all files are on one file system, so a sync that hangs would stop the others as well.
        Ok(file) => {
            if is_ours(&marker)? {
                clear(&file)?;
                eprintln!("inode {} is no longer immutable", id.inode);
            }
            forget(&file, &marker)?;
        }
        // Somebody cleared the flag and deleted the file.
        Err(e) if e.raw_os_error() == Some(sys::ESTALE) => fs::remove_file(&marker)?,
        Err(e) => return Err(e),
    }
    Ok(true)
}

/// Opens the root of a writable mount of the file system `dev`.
fn open_mount(dev: u64) -> io::Result<File> {
    let id = format!("{}:{}", sys::major(dev), sys::minor(dev));
    // Bytes: a mount point need not be UTF-8.
    fs::read("/proc/self/mountinfo")?
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&b| b == b' ').skip(2);
            (fields.next()? == id.as_bytes()).then(|| fields.nth(1))?
        })
        .filter_map(|path| File::open(OsString::from_vec(unescape(path))).ok())
        // Something else may be mounted on top.
        .filter(|root| root.metadata().is_ok_and(|m| m.dev() == dev))
        .find(|root| sys::mount_of(root).is_ok_and(|m| !m.read_only))
        .ok_or_else(|| io::Error::other("the file system is not mounted writable"))
}

/// mountinfo writes space, tab, newline and backslash as a backslash and three octal digits.
fn unescape(mut path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    while let Some((&byte, rest)) = path.split_first() {
        path = rest;
        if byte == b'\\'
            && let Some((&[a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7'], rest)) =
                path.split_first_chunk()
        {
            out.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
            path = rest;
        } else {
            out.push(byte);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_names_round_trip() {
        let id = FileId {
            fs: u64::MAX,
            inode: 42,
            handle: FileHandle::new(1, &[0, 0xff, 0x10]).unwrap(),
        };
        let name = "ffffffffffffffff-42-1-00ff10";
        assert_eq!(id.marker_name(), name);
        assert_eq!(FileId::parse(name).unwrap().marker_name(), name);
        for bad in [
            "",
            "1-42-1",
            "1-42-1-0",
            "1-42-1-zz",
            "1-x-1-00",
            "z-42-1-00",
            "1-42-1-é0",
            "1-42-1-00-x",
            "1-042-1-00",
            "01-42-1-00",
            "1-42-1-0A",
        ] {
            assert!(FileId::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn unescapes_mount_points_that_are_not_utf8() {
        assert_eq!(unescape(b"/a\\040b\\134\\011\xff"), b"/a b\\\t\xff");
        assert_eq!(unescape(b"/x\\04"), b"/x\\04");
    }

    #[test]
    fn device_lock_lasts_as_long_as_any_reference() {
        let device = File::open("/proc/self/exe").unwrap();
        let other = File::open("/proc/self/exe").unwrap();
        sys::lock_byte(&device, 7).unwrap();
        let in_flight = device.try_clone().unwrap(); // what a read in flight holds
        drop(device);
        assert!(sys::byte_is_locked(&other, 7).unwrap());
        assert!(!sys::byte_is_locked(&other, 8).unwrap());
        drop(in_flight);
        assert!(!sys::byte_is_locked(&other, 7).unwrap());
    }

    /// Run as root with STATE_DIRECTORY set to an empty directory and TEST_DIR on an ext4 file system.
    #[test]
    #[ignore = "needs root and ext4"]
    fn protects_until_all_brokers_are_done() {
        let dir = PathBuf::from(std::env::var_os("TEST_DIR").unwrap());
        let path = dir.join("p2p-broker-immutable-test");
        fs::write(&path, "data").unwrap();
        let file = File::open(&path).unwrap();
        let dev = file.metadata().unwrap().dev();
        let inode = file.metadata().unwrap().ino();
        // An already open writer must not get to free blocks either.
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        let open_device = || File::open("/proc/self/exe").unwrap();
        let immutable = || sys::inode_flags(&file).unwrap() & IMMUTABLE != 0;
        let (a, b) = (open_device(), open_device());

        let marker = marker_of(&file).unwrap();
        let set_admin_flag = |on| {
            let others = sys::inode_flags(&file).unwrap() & !IMMUTABLE;
            sys::set_inode_flags(&file, others | if on { IMMUTABLE } else { 0 }).unwrap();
        };

        protect(&file, &a).unwrap();
        protect(&file, &b).unwrap();
        assert!(immutable());
        assert_eq!(
            writer.set_len(0).unwrap_err().raw_os_error(),
            Some(sys::EPERM)
        );
        let refused = OpenOptions::new().write(true).open(&path);
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(sys::EPERM));
        assert!(fs::remove_file(&path).is_err());
        release(&file, &a).unwrap();
        assert!(immutable(), "b still has reads");
        release(&file, &b).unwrap();
        assert!(!immutable());

        // The marker stays until the cleanup. Meanwhile a flag is the administrator's, and neither a read nor the cleanup
        // clears it.
        assert!(marker.exists() && !is_ours(&marker).unwrap());
        set_admin_flag(true);
        protect(&file, &a).unwrap();
        release(&file, &a).unwrap();
        assert!(immutable());
        assert_eq!(fs::read(&marker).unwrap(), CLEARED);
        assert!(cleanup(&open_device(), dev).unwrap() && immutable() && !marker.exists());
        // Nor without a marker.
        protect(&file, &a).unwrap();
        release(&file, &a).unwrap();
        assert!(cleanup(&open_device(), dev).unwrap() && immutable() && !marker.exists());
        set_admin_flag(false);

        // But a power cut can bring our flag back, with a marker that does not say CLEARED: it is ours, a damaged one too.
        protect(&file, &a).unwrap();
        release(&file, &a).unwrap();
        for content in [&OURS[..], &b""[..]] {
            fs::write(&marker, content).unwrap();
            set_admin_flag(true);
            assert!(cleanup(&open_device(), dev).unwrap() && !immutable() && !marker.exists());
            protect(&file, &a).unwrap();
            release(&file, &a).unwrap();
        }

        // After a restart, the administrator's flag set during the cleanup window is not cleared by a read.
        fs::write(&marker, CLEARED).unwrap();
        set_admin_flag(true);
        protect(&file, &a).unwrap();
        release(&file, &a).unwrap();
        assert!(immutable() && fs::read(&marker).unwrap() == CLEARED);
        set_admin_flag(false);
        assert!(cleanup(&open_device(), dev).unwrap() && !marker.exists());

        // A killed broker with a read in flight: cleanup has to wait for it.
        protect(&file, &a).unwrap();
        let in_flight = a.try_clone().unwrap();
        drop(a);
        let cleaner = thread::spawn(move || cleanup(&open_device(), dev).unwrap());
        thread::sleep(Duration::from_millis(1500));
        assert!(immutable() && !cleaner.is_finished());
        drop(in_flight);
        assert!(cleaner.join().unwrap());
        assert!(!immutable());

        // A file whose reads go on does not keep another one waiting.
        let other_path = dir.join("p2p-broker-immutable-test-2");
        fs::write(&other_path, "data").unwrap();
        let other = File::open(&other_path).unwrap();
        let (dead, alive) = (open_device(), open_device());
        protect(&other, &dead).unwrap();
        protect(&file, &alive).unwrap();
        drop(dead);
        let cleaner = thread::spawn(move || cleanup(&open_device(), dev).unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        while sys::inode_flags(&other).unwrap() & IMMUTABLE != 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(immutable() && !cleaner.is_finished());
        drop(alive);
        assert!(cleaner.join().unwrap() && !immutable());

        // Nor does one whose lock somebody has, whichever of them the cleanup comes to first.
        for (busy, free) in [(&file, &other), (&other, &file)] {
            let dead = open_device();
            // In the same order both times: the order of the markers can depend on it.
            protect(&file, &dead).unwrap();
            protect(&other, &dead).unwrap();
            drop(dead);
            let is_immutable = |file| sys::inode_flags(file).unwrap() & IMMUTABLE != 0;
            thread::scope(|scope| {
                let lock = FileLock::new(dev, busy.metadata().unwrap().ino()).unwrap();
                let cleaner = scope.spawn(|| cleanup(&open_device(), dev).unwrap());
                let deadline = Instant::now() + Duration::from_secs(10);
                while is_immutable(free) {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(is_immutable(busy));
                drop(lock);
                assert!(cleaner.join().unwrap() && !is_immutable(busy));
            });
        }
        fs::remove_file(&other_path).unwrap();

        // A lock on one file does not hold up another. On the same file, a request gives up after a while.
        let _busy = FileLock::new(dev, 1).unwrap();
        let busy = FileLock::new(dev, inode).unwrap();
        assert_eq!(
            protect(&file, &b).unwrap_err().raw_os_error(),
            Some(sys::EAGAIN)
        );
        assert!(!sys::byte_is_locked(&open_device(), inode).unwrap() && !immutable());
        drop(busy);

        // One that gives up also undoes the flag if the last reader left it because of our lock.
        let reader = open_device();
        protect(&file, &reader).unwrap();
        let busy = FileLock::new(dev, inode).unwrap();
        thread::scope(|scope| {
            let late = scope.spawn(|| protect(&file, &b));
            let wait_until_late_lock_is = |locked| {
                while sys::byte_is_locked(&reader, inode).unwrap() != locked {
                    thread::sleep(Duration::from_millis(1));
                }
            };
            wait_until_late_lock_is(true);
            sys::unlock_byte(&reader, inode).unwrap();
            // It has given up, and now waits for the file's lock once more.
            wait_until_late_lock_is(false);
            drop(busy);
            assert!(late.join().unwrap().is_err());
        });
        assert!(!immutable());

        // The next request also undoes what a dead broker left behind.
        let dead = open_device();
        protect(&file, &dead).unwrap();
        drop(dead);
        assert!(immutable());
        protect(&file, &b).unwrap();
        release(&file, &b).unwrap();
        assert!(!immutable());

        // A marker without content may not be on disk yet: it is made again.
        fs::write(&marker, "").unwrap();
        protect(&file, &b).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), OURS);
        release(&file, &b).unwrap();

        // The administrator clears the flag during a read.
        protect(&file, &b).unwrap();
        set_admin_flag(false);
        release(&file, &b).unwrap();
        assert!(!immutable() && !is_ours(&marker).unwrap());
        assert!(cleanup(&b, dev).unwrap() && marker_names().unwrap().is_empty());

        // A marker of another file system is left alone.
        let foreign = markers().join("1-2-1-00");
        File::create(&foreign).unwrap();
        assert!(!cleanup(&b, dev).unwrap());
        fs::remove_file(&foreign).unwrap();

        // Without room for a marker the file is not touched, and the request fails.
        fs::remove_dir(markers()).unwrap();
        fs::write(markers(), "in the way").unwrap();
        assert!(protect(&file, &b).is_err());
        assert!(!immutable() && !sys::byte_is_locked(&open_device(), inode).unwrap());
        fs::remove_file(markers()).unwrap();

        writer.set_len(0).unwrap();
        fs::remove_file(&path).unwrap();
    }
}
