use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;

/// Open the advisory lock file under the allocator root path.
pub(crate) fn open_lock_file(root_path: &Path) -> anyhow::Result<fs::File> {
    let path = root_path.join("lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path.clone())?;
    Ok(file)
}

/// Store a serializable value as pretty JSON with atomic file replacement.
pub(crate) fn store_json_pretty_to_file<T>(path: &Path, val: &T) -> anyhow::Result<()>
where
    T: Serialize,
{
    Ok(store_to_file_with(path, |f| {
        let mut writer = io::BufWriter::new(f);
        serde_json::to_writer_pretty(&mut writer, val)?;
        writer.flush()?;
        Ok::<_, io::Error>(())
    })
    .and_then(|res| res)?)
}

fn store_to_file_with<E, F>(path: &Path, f: F) -> io::Result<Result<(), E>>
where
    F: Fn(&mut dyn io::Write) -> Result<(), E>,
{
    std::fs::create_dir_all(path.parent().expect("not a root path"))?;
    let tmp_path = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp_path)?;
    if let Err(err) = f(&mut file) {
        return Ok(Err(err));
    }
    file.flush()?;
    file.sync_data()?;
    drop(file);
    std::fs::rename(tmp_path, path)?;
    Ok(Ok(()))
}
