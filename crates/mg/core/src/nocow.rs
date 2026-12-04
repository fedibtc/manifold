//! Sets btrfs copy-on-write for the seats' files.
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
//! below it on the same mount. Files created from then on, such as each
//! database's next log and tables, are then overwritten in place. Files that
//! already hold data keep copy-on-write; RocksDB writes each table once and
//! starts a new log when it opens, so those are not the files that sync. A
//! seat that a restore writes into place comes from `restore-staging/`,
//! outside `seats/`, and so switches at the next start.
//!
//! btrfs keeps no checksums for `No_COW` data, and does not repair it from
//! a mirror copy. RocksDB checksums its own blocks and log records, but a
//! log replay that meets a bad record from a stale mirror stops there
//! without an error. So on a filesystem that spans more than one device the
//! daemon clears `No_COW` from the same directories instead, which matters
//! when a filesystem gained a device since an earlier start: files created
//! from then on have copy-on-write and checksums again. Files created while
//! the filesystem had one device keep `No_COW`; compaction replaces tables
//! over time, and each start begins a new log. An operator who wants every
//! file checksummed at once stops the MG and copies each seat's
//! `data/database` directory to a new directory beside it (`cp -a`), then
//! swaps the copy in by renaming. The walk does not cross into another
//! mount, which could be a filesystem whose devices it has not counted, and
//! everything outside `seats/`, such as the daemon's own database with the
//! root identity and its wallet, keeps btrfs's checksums.

use std::ffi::CString;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{AtFlags, Dir, FileType, IFlags, Mode, OFlags, StatxFlags};
use rustix::io::Errno;

#[cfg(test)]
#[path = "../tests/nocow.rs"]
mod tests;

/// What [`set_seats_copy_on_write`] did.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    /// How many devices the filesystem of the seats spans. On one, the
    /// seats' new files are written without copy-on-write; on more, with.
    pub devices: u64,
    /// Directories whose attribute it changed.
    pub changed: usize,
    /// Directories it could not change or read; their subtrees were skipped.
    pub failed: usize,
    /// Directories that are another mount, left alone with their subtrees.
    pub other_mounts: usize,
}

impl Outcome {
    /// Whether the seats' new files are written without copy-on-write.
    pub fn no_cow(&self) -> bool {
        self.devices == 1
    }
}

/// Set `No_COW` on `seats_dir`, which must be on btrfs, and on every
/// directory below it on the same mount, if the filesystem spans one
/// device; clear it from them if it spans more. `seats_dir` itself may be a
/// symlink; nothing below it is followed. A directory that fails is logged
/// and counted, and the walk goes on without its subtree.
pub fn set_seats_copy_on_write(seats_dir: &Path) -> std::io::Result<Outcome> {
    let root = rustix::fs::open(
        seats_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let devices = btrfs_device_count(&root)?;
    let mount = mount_id(&root)?;
    let mut outcome = Outcome {
        devices,
        changed: 0,
        failed: 0,
        other_mounts: 0,
    };
    let no_cow = outcome.no_cow();
    let mut pending = Some((root, seats_dir.to_path_buf()));
    // Directories whose children are still to open, each with its path for
    // the logs. An `Arc` keeps a parent open only while children remain.
    let mut parents: Vec<(Arc<OwnedFd>, PathBuf, Vec<CString>)> = Vec::new();
    loop {
        let (dir, path) = if let Some(next) = pending.take() {
            next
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
            let dir = match opened {
                Ok(dir) => dir,
                // Replaced by a symlink or a file since it was listed.
                Err(Errno::LOOP | Errno::NOTDIR | Errno::NOENT) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "cannot open a seat directory to set its copy-on-write");
                    outcome.failed += 1;
                    continue;
                }
            };
            match mount_id(&dir) {
                Ok(id) if id == mount => {}
                Ok(_) => {
                    tracing::info!(path = %path.display(), "left a mount below the seats directory alone");
                    outcome.other_mounts += 1;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "cannot tell the mount of a seat directory");
                    outcome.failed += 1;
                    continue;
                }
            }
            (dir, path)
        } else {
            break;
        };
        match set_no_cow(&dir, no_cow) {
            Ok(true) => outcome.changed += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot set copy-on-write for a seat directory");
                outcome.failed += 1;
                continue;
            }
        }
        match child_directories(&dir) {
            Ok(names) if names.is_empty() => {}
            Ok(names) => parents.push((Arc::new(dir), path, names)),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot list a seat directory to set its copy-on-write");
                outcome.failed += 1;
            }
        }
    }
    Ok(outcome)
}

/// Give `dir` `No_COW` or take it away; whether that changed it.
fn set_no_cow(dir: &OwnedFd, no_cow: bool) -> std::io::Result<bool> {
    let flags = rustix::fs::ioctl_getflags(dir.as_fd())?;
    if flags.contains(IFlags::NOCOW) == no_cow {
        return Ok(false);
    }
    rustix::fs::ioctl_setflags(dir.as_fd(), flags ^ IFlags::NOCOW)?;
    Ok(true)
}

/// The id of the mount `dir` is on (Linux 5.8 and later).
fn mount_id(dir: &OwnedFd) -> std::io::Result<u64> {
    let stat = rustix::fs::statx(dir, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if !StatxFlags::from_bits_retain(stat.stx_mask).contains(StatxFlags::MNT_ID) {
        return Err(std::io::Error::other(
            "the kernel does not report mount ids",
        ));
    }
    Ok(stat.stx_mnt_id)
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
