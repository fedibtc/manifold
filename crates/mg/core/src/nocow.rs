//! Turns off btrfs copy-on-write for the MG data directory.
//!
//! Every seat database syncs its write-ahead log for each consensus unit.
//! On btrfs, each such sync of a copy-on-write file rewrites the file's
//! extent and checksum metadata as well as the data, so a seat writes about
//! twice as much as it does with copy-on-write off (a lab measurement of
//! the seats' sync pattern). The databases keep their own block checksums,
//! so they do not need btrfs's data checksums, which copy-on-write off also
//! turns off.
//!
//! The `No_COW` attribute (`chattr +C`) only takes effect on a file created
//! empty, and a new file takes it from its directory. So the daemon sets it
//! on every directory under the data directory at start, before it opens
//! any database: files created from then on, such as each database's next
//! log and tables, are written in place. Files that already hold data keep
//! copy-on-write; RocksDB writes each table once and starts a new log when
//! it opens, so those are not the files that sync.

use std::os::fd::AsFd;
use std::path::Path;

use anyhow::Context as _;
use rustix::fs::{IFlags, Mode, OFlags};

#[cfg(test)]
#[path = "../tests/nocow.rs"]
mod tests;

/// Set `No_COW` on `data_dir` and every directory below it that lacks it,
/// without following symlinks. Returns how many directories it changed.
/// Call it only on btrfs: other filesystems reject or ignore the attribute.
pub fn disable_copy_on_write(data_dir: &Path) -> anyhow::Result<usize> {
    let mut changed = 0;
    let mut pending = vec![data_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let fd = rustix::fs::open(
            &dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .with_context(|| format!("open {}", dir.display()))?;
        let flags = rustix::fs::ioctl_getflags(fd.as_fd())
            .with_context(|| format!("read the attributes of {}", dir.display()))?;
        if !flags.contains(IFlags::NOCOW) {
            rustix::fs::ioctl_setflags(fd.as_fd(), flags | IFlags::NOCOW)
                .with_context(|| format!("set No_COW on {}", dir.display()))?;
            changed += 1;
        }
        for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry.with_context(|| format!("read {}", dir.display()))?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(changed)
}
