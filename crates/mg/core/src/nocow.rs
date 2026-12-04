//! Turns off btrfs copy-on-write for the seats' files.
//!
//! Every seat database syncs its write-ahead log for each consensus unit.
//! On btrfs, each such sync of a copy-on-write file also rewrites the file's
//! extent and checksum metadata. In a lab measurement of the seats' sync
//! pattern, turning copy-on-write off for the whole data directory halved
//! what the seats wrote to the disk.
//!
//! The `No_COW` attribute (`chattr +C`) only takes effect on a file created
//! empty, and a new file or directory takes it from its parent. So at start,
//! before any seat runs, the daemon sets it on `seats/` and every directory
//! below it. Files created from then on, such as each database's next log
//! and tables, are then overwritten in place. Files that already hold data
//! keep copy-on-write; RocksDB writes each table once and starts a new log
//! when it opens, so those are not the files that sync. A seat that a
//! restore writes into place comes from `restore-staging/`, outside
//! `seats/`, and so switches at the next start.
//!
//! btrfs keeps no checksums for `No_COW` data, and does not repair it from
//! a mirror copy. RocksDB checksums its own blocks and log records, but a
//! log replay that meets a bad record from a stale mirror stops there
//! without an error. So the daemon leaves copy-on-write on when the
//! filesystem spans more than one device, and everything outside `seats/`,
//! such as the daemon's own database with the root identity and its wallet,
//! keeps btrfs's checksums.

use std::ffi::CString;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{Dir, FileType, IFlags, Mode, OFlags};
use rustix::io::Errno;

#[cfg(test)]
#[path = "../tests/nocow.rs"]
mod tests;

/// What [`disable_copy_on_write`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The filesystem spans this many devices, so copy-on-write stays on.
    MultiDevice { devices: u64 },
    /// It set `No_COW` on `changed` directories. `failed` directories could
    /// not be changed or read, and their subtrees were skipped.
    Walked { changed: usize, failed: usize },
}

/// Set `No_COW` on `seats_dir`, which must be on btrfs, and on every
/// directory below it that lacks it, unless the filesystem spans more than
/// one device. `seats_dir` itself may be a symlink; nothing below it is
/// followed. A directory that fails is logged and counted, and the walk
/// goes on without its subtree.
pub fn disable_copy_on_write(seats_dir: &Path) -> std::io::Result<Outcome> {
    let root = rustix::fs::open(
        seats_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let devices = btrfs_device_count(&root)?;
    if devices != 1 {
        return Ok(Outcome::MultiDevice { devices });
    }
    let mut changed = 0;
    let mut failed = 0;
    let mut pending: Vec<(OwnedFd, PathBuf)> = vec![(root, seats_dir.to_path_buf())];
    // Directories whose children are still to open, each with its path for
    // the logs. An `Arc` keeps a parent open only while children remain.
    let mut parents: Vec<(Arc<OwnedFd>, PathBuf, Vec<CString>)> = Vec::new();
    loop {
        let (dir, path) = if let Some((dir, path)) = pending.pop() {
            (dir, path)
        } else if let Some((parent, parent_path, mut names)) = parents.pop() {
            let Some(name) = names.pop() else { continue };
            let path = parent_path.join(name.to_string_lossy().as_ref());
            let opened = rustix::fs::openat(
                &*parent,
                &name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            );
            parents.push((parent, parent_path, names));
            match opened {
                Ok(dir) => (dir, path),
                // Replaced by a symlink or a file since it was listed.
                Err(Errno::LOOP | Errno::NOTDIR | Errno::NOENT) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "cannot open a seat directory to turn off copy-on-write");
                    failed += 1;
                    continue;
                }
            }
        } else {
            break;
        };
        match set_nocow(&dir) {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot turn off copy-on-write for a seat directory");
                failed += 1;
                continue;
            }
        }
        match child_directories(&dir) {
            Ok(names) if names.is_empty() => {}
            Ok(names) => parents.push((Arc::new(dir), path, names)),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot list a seat directory to turn off copy-on-write");
                failed += 1;
            }
        }
    }
    Ok(Outcome::Walked { changed, failed })
}

/// Set `No_COW` on `dir`; whether it lacked it.
fn set_nocow(dir: &OwnedFd) -> std::io::Result<bool> {
    let flags = rustix::fs::ioctl_getflags(dir.as_fd())?;
    if flags.contains(IFlags::NOCOW) {
        return Ok(false);
    }
    rustix::fs::ioctl_setflags(dir.as_fd(), flags | IFlags::NOCOW)?;
    Ok(true)
}

/// The names of `dir`'s entries that may be directories. An entry whose
/// type the listing does not give is tried; opening it refuses a
/// non-directory.
fn child_directories(dir: &OwnedFd) -> std::io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        if matches!(entry.file_type(), FileType::Directory | FileType::Unknown) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// `struct btrfs_ioctl_fs_info_args` from `linux/btrfs.h`.
#[repr(C)]
struct BtrfsFsInfoArgs {
    max_id: u64,
    num_devices: u64,
    fsid: [u8; 16],
    nodesize: u32,
    sectorsize: u32,
    clone_alignment: u32,
    csum_type: u16,
    csum_size: u16,
    /// In: which optional fields to fill; zero asks for none.
    flags: u64,
    generation: u64,
    metadata_uuid: [u8; 16],
    reserved: [u8; 944],
}

const _: () = assert!(std::mem::size_of::<BtrfsFsInfoArgs>() == 1024);

/// `BTRFS_IOC_FS_INFO`: `_IOR(BTRFS_IOCTL_MAGIC, 31, ...)`.
const BTRFS_IOC_FS_INFO: rustix::ioctl::Opcode =
    rustix::ioctl::opcode::read::<BtrfsFsInfoArgs>(0x94, 31);

/// How many devices the btrfs filesystem holding `fd` spans.
fn btrfs_device_count(fd: &OwnedFd) -> std::io::Result<u64> {
    let mut args = BtrfsFsInfoArgs {
        max_id: 0,
        num_devices: 0,
        fsid: [0; 16],
        nodesize: 0,
        sectorsize: 0,
        clone_alignment: 0,
        csum_type: 0,
        csum_size: 0,
        flags: 0,
        generation: 0,
        metadata_uuid: [0; 16],
        reserved: [0; 944],
    };
    // SAFETY: the opcode is BTRFS_IOC_FS_INFO, whose argument is the
    // 1024-byte `struct btrfs_ioctl_fs_info_args` that `BtrfsFsInfoArgs`
    // mirrors, and the kernel writes only within it.
    unsafe {
        rustix::ioctl::ioctl(
            fd,
            rustix::ioctl::Updater::<BTRFS_IOC_FS_INFO, _>::new(&mut args),
        )?;
    }
    Ok(args.num_devices)
}
