use std::fs::File;
use std::io;
use std::path::{Component, Path};

/// Access mode for the root of the walk, which is only searched, not read.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ROOT_ACCESS: rustix::fs::OFlags = rustix::fs::OFlags::PATH;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const ROOT_ACCESS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY;

/// One validated directory descriptor anchoring all journal operations.
pub(crate) struct AnchoredDirectory(pub(crate) File);

impl AnchoredDirectory {
    /// Durably create and safely open a journal directory without following links.
    ///
    /// `/` itself need not be readable, only searchable: hardened hosts may
    /// deny listing it. Creating a missing top-level directory does need it
    /// readable, to sync the new entry.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        Self::open_below(Path::new("/"), &std::path::absolute(path)?)
    }

    /// Walk the components of `path` from the directory `root`.
    fn open_below(root: &Path, path: &Path) -> io::Result<Self> {
        let flags = rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC;
        let mut current = File::from(rustix::fs::open(
            root,
            ROOT_ACCESS
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?);
        for component in path.components() {
            let Component::Normal(name) = component else {
                if matches!(component, Component::RootDir) {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "journal path contains a non-normal component",
                ));
            };
            let next = match rustix::fs::openat(&current, name, flags, rustix::fs::Mode::empty()) {
                Ok(next) => next,
                Err(error) if error == rustix::io::Errno::NOENT => {
                    // The root handle may be unable to sync. Reopen the parent
                    // before creating anything, so that a parent which cannot
                    // be synced is left unchanged.
                    let parent = File::from(rustix::fs::openat(
                        &current,
                        ".",
                        flags,
                        rustix::fs::Mode::empty(),
                    )?);
                    rustix::fs::mkdirat(
                        &parent,
                        name,
                        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR | rustix::fs::Mode::XUSR,
                    )?;
                    parent.sync_all()?;
                    rustix::fs::openat(&parent, name, flags, rustix::fs::Mode::empty())?
                }
                Err(error) => return Err(error.into()),
            };
            current = File::from(next);
        }
        let directory = Self(current);
        rustix::fs::fchmod(
            &directory.0,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR | rustix::fs::Mode::XUSR,
        )?;
        Ok(directory)
    }

    /// Open one regular child without following a final symbolic link.
    pub(crate) fn open_file(
        &self,
        name: &str,
        flags: rustix::fs::OFlags,
        mode: rustix::fs::Mode,
    ) -> io::Result<File> {
        let fd = rustix::fs::openat(
            &self.0,
            name,
            flags
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK,
            mode,
        )?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "journal entry is not a regular file",
            ));
        }
        Ok(file)
    }

    /// Unlink one child of the anchored directory.
    pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
        rustix::fs::unlinkat(&self.0, name, rustix::fs::AtFlags::empty()).map_err(Into::into)
    }

    /// Durably commit directory-entry changes.
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    /// Publish a hard link without replacing an existing destination.
    pub(crate) fn link(&self, old: &str, new: &str) -> io::Result<()> {
        rustix::fs::linkat(&self.0, old, &self.0, new, rustix::fs::AtFlags::empty())
            .map_err(Into::into)
    }
}

/// Reject a multiply linked regular journal entry.
pub(crate) fn validate_single_link(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if file.metadata()?.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "journal entry has an unexpected link count",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "anchored_directory/tests.rs"]
mod tests;
