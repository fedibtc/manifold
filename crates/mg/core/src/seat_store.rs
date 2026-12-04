//! Where a seat's `fedimintd` database lives, and the way between the two
//! places.
//!
//! A seat's consensus database is either its own RocksDB at
//! `seats/<n>/data/database` (the *per-seat* store, the only one before
//! single-process seats) or a partition of the MG's one *shared* RocksDB,
//! under a key prefix derived from the seat number. A marker file,
//! `seats/<n>/store`, names the store that is authoritative; a seat without
//! one is per-seat, as every seat written before the marker existed.
//!
//! [`SeatStorage::migrate`] moves a stopped seat between the stores with one
//! copy routine for both directions: write the `copying-to-*` marker, clear
//! the destination, copy every key/value from the source in batches, compare
//! the entry count and a digest of every pair on both sides, flip the marker,
//! and only then delete the source. [`SeatStorage::settle`], run for every
//! seat before it starts, finishes whatever a crash interrupted from the
//! marker alone: during a copy the source stays authoritative, so the
//! destination is cleared and the copy restarts. A seat therefore never runs
//! from two stores, nor from a partial copy.
//!
//! A seat that leaves its per-seat store keeps `data/database` as a regular
//! file, the *fence*: an MG release before the shared store would otherwise
//! open an empty database at that path and run the seat from it, while
//! RocksDB refuses to open a file.
//!
//! A directory at `data/database` always wins over the marker. Until the
//! fence stands, an older release that runs the seat writes there, so a
//! settle never deletes that directory: it makes the per-seat store
//! authoritative again and moves the seat from it. A seat created under the
//! shared runtime stays without a marker until its first open, which writes
//! the marker and the fence together.
//!
//! A seat that cannot move (no space, a filesystem without the atomic
//! renames the fence needs, an unreadable source) stays where its data is;
//! [`prepare_seats`] moves the other seats and starts every one.

use std::io;
use std::path::{Path, PathBuf};

use fedi_decentralized_domain::SeatRuntime;
use fedimint_core::db::{Database, DatabaseError, IDatabaseTransactionOpsCore as _};
use fedimint_core::module::registry::ModuleRegistry;
use fedimint_server::config::io::DB_FILE;
use futures::{FutureExt as _, StreamExt as _};
use sha2::{Digest as _, Sha256};

use crate::facts::SeatNo;
use crate::seat_process::{SeatProcessConfig, seat_data_dir, seat_dir};

/// The store a seat runs from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeatStore {
    /// The seat's own RocksDB at `data/database`.
    PerSeat,
    /// The seat's partition of the MG's shared RocksDB.
    Shared,
}

impl SeatStore {
    /// Where `runtime` runs a seat that has a choice.
    pub fn of_runtime(runtime: SeatRuntime) -> Self {
        match runtime {
            SeatRuntime::PerProcess | SeatRuntime::SingleProcess => Self::PerSeat,
            SeatRuntime::SingleProcessSharedDb => Self::Shared,
        }
    }
}

/// How the daemon runs its seats once [`prepare_seats`] has placed them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeatPlacement {
    /// Where a seat that has a choice runs.
    pub new_seats: SeatStore,
    /// Whether the seats run in the seats host.
    pub hosted: bool,
    /// Whether the host opens the shared store.
    pub open_shared: bool,
}

impl SeatPlacement {
    /// Under `runtime`, with a seat's data left in the shared store if
    /// `shared_in_use`. Only the seats host opens the shared store, so a
    /// seat that could not move back runs there whatever `runtime` says,
    /// and with it every other seat: the next start tries the move again.
    pub fn new(runtime: SeatRuntime, shared_in_use: bool) -> Self {
        let new_seats = SeatStore::of_runtime(runtime);
        let open_shared = new_seats == SeatStore::Shared || shared_in_use;
        Self {
            new_seats,
            hosted: runtime != SeatRuntime::PerProcess || open_shared,
            open_shared,
        }
    }
}

/// The persisted marker: the authoritative store, and whether a copy away
/// from it is in progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeatStoreMarker {
    PerSeat,
    /// Per-seat is authoritative; the shared partition is a partial copy.
    CopyingToShared,
    Shared,
    /// Shared is authoritative; the per-seat store is a partial copy.
    CopyingToPerSeat,
}

impl SeatStoreMarker {
    /// The store holding the seat's data.
    pub fn authoritative(self) -> SeatStore {
        match self {
            Self::PerSeat | Self::CopyingToShared => SeatStore::PerSeat,
            Self::Shared | Self::CopyingToPerSeat => SeatStore::Shared,
        }
    }

    fn token(self) -> &'static str {
        match self {
            Self::PerSeat => "per-seat",
            Self::CopyingToShared => "copying-to-shared",
            Self::Shared => "shared",
            Self::CopyingToPerSeat => "copying-to-per-seat",
        }
    }

    fn parse(token: &str) -> Option<Self> {
        [
            Self::PerSeat,
            Self::CopyingToShared,
            Self::Shared,
            Self::CopyingToPerSeat,
        ]
        .into_iter()
        .find(|marker| marker.token() == token)
    }
}

/// The MG's one shared RocksDB, holding the partition of every shared seat.
#[derive(Clone, Debug)]
pub struct SharedStore(Database);

impl SharedStore {
    /// Wrap the database the caller opened, unpartitioned: the seat
    /// prefixes are absolute.
    pub fn new(database: Database) -> Self {
        Self(database)
    }

    /// One seat's partition. Fixed width, so no seat's prefix is a prefix of
    /// another's.
    fn partition(&self, seat_no: SeatNo) -> Database {
        let mut prefix = Vec::with_capacity(5);
        prefix.push(SHARED_SEAT_PREFIX_TAG);
        prefix.extend_from_slice(&seat_no.0.to_be_bytes());
        self.0.with_prefix(prefix)
    }
}

/// First byte of every seat partition in the shared store, leaving the rest
/// of the key space to anything else the MG may keep there.
const SHARED_SEAT_PREFIX_TAG: u8 = 0xF0;

/// Name of the marker file in the seat directory.
const MARKER_FILE: &str = "store";
/// The per-seat store being copied into, beside `database`; swapped into
/// place whole. Without a dot: the RocksDB lock file is named by replacing
/// the extension.
const STAGING_DIR: &str = "database-staging";
/// The fence being written, swapped with the per-seat store it replaces.
const FENCE_STAGING: &str = "database-fence";
/// The fence's contents, for an operator who finds it.
const FENCE_CONTENTS: &str = "This seat's database is in the MG's shared store (see ../store).\n\
This file stands where the per-seat RocksDB was so that an MG release \
without the shared store fails to open it instead of starting an empty one.\n";

/// Scratch files that check the filesystem supports the renames the fence
/// needs, created and removed before anything moves.
const PROBE_FILES: [&str; 2] = ["store-probe-a", "store-probe-b"];
/// `fedimintd`'s database checkpoints in its data directory: hard links to
/// the per-seat store's files, so they would keep its space in use.
const CHECKPOINTS_DIR: &str = "db_checkpoints";
/// Free space a copy leaves untouched beyond twice the data it writes:
/// RocksDB writes the data to its log and its tables before compacting.
const SPACE_MARGIN: u64 = 256 << 20;

/// Entries per write transaction while copying or clearing.
const BATCH_ENTRIES: usize = 4096;
/// Key and value bytes per write transaction while copying.
const BATCH_BYTES: usize = 4 << 20;

/// One seat's store layout on disk. Serializable for the seats host, which
/// opens a shared seat's partition where the daemon says it is.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SeatStorage {
    seat_no: SeatNo,
    /// `seats/<n>`, holding the marker.
    root: PathBuf,
    /// `seats/<n>/data`, `fedimintd`'s data directory.
    data: PathBuf,
}

impl SeatStorage {
    pub fn new(process: &SeatProcessConfig, seat_no: SeatNo) -> Self {
        Self {
            seat_no,
            root: seat_dir(process, seat_no),
            data: seat_data_dir(process, seat_no),
        }
    }

    /// The persisted marker; [`SeatStoreMarker::PerSeat`] when there is
    /// none. A cheap synchronous read, so a caller can skip opening the
    /// shared store when no seat needs it.
    pub fn marker(&self) -> Result<SeatStoreMarker, SeatStoreError> {
        let path = self.marker_path();
        match std::fs::read_to_string(&path) {
            Ok(token) => {
                SeatStoreMarker::parse(token.trim_end()).ok_or(SeatStoreError::UnknownMarker(token))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SeatStoreMarker::PerSeat),
            Err(source) => Err(SeatStoreError::io("read marker", path, source)),
        }
    }

    /// Bring the seat to a consistent store and return it. Run for every
    /// seat, stopped, before it starts: completes a migration a crash
    /// interrupted (clearing the partial copy and copying again from the
    /// authoritative store), and removes what a crash left of a deleted
    /// source.
    pub async fn settle(&self, shared: &SharedStore) -> Result<SeatStore, SeatStoreError> {
        Run::new(self, shared).settle().await
    }

    /// Move a stopped seat's data to `to` (nothing if it is already there).
    /// Neither the per-seat RocksDB nor the seat's shared partition may be in
    /// use. Safe to interrupt anywhere; [`Self::settle`] completes it.
    pub async fn migrate(&self, shared: &SharedStore, to: SeatStore) -> Result<(), SeatStoreError> {
        Run::new(self, shared).migrate(to).await
    }

    /// The store to launch the stopped seat on, under an MG whose seats run
    /// from `runtime`. Every seat was settled at startup ([`prepare_seats`]),
    /// except one created since: a seat without a per-seat store yet runs
    /// from the shared store, since there is nothing to copy. It stays
    /// without a marker until [`Self::open_shared`] places it, so an older
    /// release that runs it meanwhile writes an ordinary per-seat store.
    /// Anything else keeps its store until the next startup moves it.
    pub async fn store_for_launch(&self, runtime: SeatStore) -> Result<SeatStore, SeatStoreError> {
        match self.marker()? {
            SeatStoreMarker::PerSeat
                if runtime == SeatStore::Shared
                    && kind(&self.database_path()).await? == PathKind::Absent =>
            {
                if let Err(error) = check_renames(self.probe_dir().await?).await {
                    tracing::warn!(
                        seat_no = self.seat_no.0,
                        %error,
                        "Seat stays in its per-seat store: the filesystem cannot fence it"
                    );
                    return Ok(SeatStore::PerSeat);
                }
                Ok(SeatStore::Shared)
            }
            SeatStoreMarker::PerSeat => Ok(SeatStore::PerSeat),
            SeatStoreMarker::Shared => Ok(SeatStore::Shared),
            SeatStoreMarker::CopyingToShared | SeatStoreMarker::CopyingToPerSeat => Err(
                SeatStoreError::Inconsistent("seat launched before its store was settled"),
            ),
        }
    }

    /// The database a shared seat runs from. Fences `data/database` first, so
    /// that an older MG never starts this seat on an empty per-seat store. A
    /// seat opened for the first time gets its marker here, just before its
    /// fence: its partition must be empty.
    pub async fn open_shared(&self, shared: &SharedStore) -> Result<Database, SeatStoreError> {
        let marker = self.marker()?;
        let partition = shared.partition(self.seat_no);
        match (marker, kind(&self.database_path()).await?) {
            (SeatStoreMarker::Shared, PathKind::File) => {}
            (SeatStoreMarker::Shared | SeatStoreMarker::PerSeat, PathKind::Absent) => {
                if tally(&partition).await? != Tally::default() {
                    return Err(SeatStoreError::Inconsistent(
                        "unfenced seat has data in its shared partition",
                    ));
                }
                if marker == SeatStoreMarker::PerSeat {
                    self.write_marker(SeatStoreMarker::Shared).await?;
                }
                fence(self, &mut |_| Ok(())).await?;
            }
            (SeatStoreMarker::Shared, PathKind::Dir) => {
                return Err(SeatStoreError::Inconsistent(
                    "shared seat still has a per-seat store; settle it first",
                ));
            }
            _ => {
                return Err(SeatStoreError::Inconsistent(
                    "seat is not settled on the shared store",
                ));
            }
        }
        Ok(partition)
    }

    /// Delete a removed seat's shared partition and its marker. The caller
    /// removes the data directory.
    pub async fn remove(&self, shared: &SharedStore) -> Result<(), SeatStoreError> {
        clear(&shared.partition(self.seat_no), BATCH_ENTRIES, &mut |_| {
            Ok(())
        })
        .await?;
        match tokio::fs::remove_file(self.marker_path()).await {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(SeatStoreError::io(
                    "remove marker",
                    self.marker_path(),
                    source,
                ));
            }
        }
        sync_dir(&self.root).await
    }

    fn marker_path(&self) -> PathBuf {
        self.root.join(MARKER_FILE)
    }

    fn database_path(&self) -> PathBuf {
        self.data.join(DB_FILE)
    }

    fn staging_path(&self) -> PathBuf {
        self.data.join(STAGING_DIR)
    }

    /// The directory of the seat's shared store: `seats/shared` beside
    /// `seats/<n>`, as [`shared_database_path`] places it.
    fn shared_dir(&self) -> PathBuf {
        self.root
            .parent()
            .map_or_else(|| self.root.clone(), |seats| seats.join("shared"))
    }

    /// Where to check the filesystem the fence goes on: the data directory,
    /// or the seat directory above it before the data directory exists.
    async fn probe_dir(&self) -> Result<&Path, SeatStoreError> {
        Ok(if kind(&self.data).await? == PathKind::Dir {
            &self.data
        } else {
            &self.root
        })
    }

    /// Write-temp, fsync, rename, fsync the directory: the marker is one
    /// value or the other, never torn, and durable before the step after it.
    async fn write_marker(&self, marker: SeatStoreMarker) -> Result<(), SeatStoreError> {
        let path = self.marker_path();
        let staged = path.with_extension("tmp");
        write_synced(&staged, format!("{}\n", marker.token()).as_bytes()).await?;
        tokio::fs::rename(&staged, &path)
            .await
            .map_err(|source| SeatStoreError::io("install marker", path.clone(), source))?;
        sync_dir(&self.root).await
    }
}

/// The MG's shared RocksDB.
pub fn shared_database_path(process: &SeatProcessConfig) -> PathBuf {
    shared_dir(process).join(DB_FILE)
}

/// Move every stopped seat in `seats` to `to`, finishing whatever a crash
/// interrupted, before any seat starts. Opens the shared store only if
/// something is or was in it, and closes it before returning: the seats
/// host opens it itself. Once no seat directory names the shared store, the
/// shared store holds nothing authoritative and is deleted.
///
/// A seat that cannot move is put back on the store that holds its data,
/// and the others still move: one seat's full disk or unreadable store
/// never keeps the MG from starting. Its launch fails only if even that was
/// impossible. Returns whether a seat's data is still in the shared store,
/// which the seats host then has to open whatever `to` is.
pub async fn prepare_seats(
    process: &SeatProcessConfig,
    seats: &[SeatNo],
    to: SeatStore,
) -> Result<bool, SeatStoreError> {
    let shared_path = shared_database_path(process);
    let deleting = deleting_path(process);
    // A deletion a crash interrupted: nothing in it is authoritative.
    remove_any(&deleting).await?;
    let marked = marked_seats(process).await?;
    if kind(&shared_path).await? == PathKind::Absent {
        // Opening would create it empty: a seat whose data it holds would
        // then move or run from nothing.
        if marked
            .iter()
            .any(|marker| marker.authoritative() == SeatStore::Shared)
        {
            return Err(SeatStoreError::Inconsistent(
                "a seat's data is in a shared store that does not exist",
            ));
        }
        if to == SeatStore::PerSeat {
            // A first creation that stopped before the database leaves an
            // empty `seats/shared`, which the downgrade check waits on.
            delete_shared_store(process).await?;
            return Ok(false);
        }
    }
    if to == SeatStore::PerSeat && marked.is_empty() {
        delete_shared_store(process).await?;
        return Ok(false);
    }
    {
        let shared = SharedStore::new(open_per_seat(&shared_path).await?);
        // Opening may have created `seats/shared/database`: its entries must
        // be durable before a fence makes a seat depend on them.
        sync_ancestors(&shared_path, &process.data_root).await?;
        for &seat_no in seats {
            let seat = SeatStorage::new(process, seat_no);
            if let Err(error) = contained(prepare_seat(&seat, &shared, to)).await {
                tracing::warn!(
                    seat_no = seat_no.0,
                    %error,
                    "Could not move a seat's store; keeping it where its data is"
                );
                if let Err(error) = contained(put_back(&seat, &shared)).await {
                    tracing::warn!(
                        seat_no = seat_no.0,
                        %error,
                        "Could not put a seat back on the store that holds its data"
                    );
                }
            }
        }
    }
    let shared_in_use = !marked_seats(process).await?.is_empty();
    if to == SeatStore::PerSeat && !shared_in_use {
        delete_shared_store(process).await?;
    }
    Ok(shared_in_use)
}

/// Run one seat's step, with a panic as its error. RocksDB scans panic on a
/// read error ([`fedimint_rocksdb`] has no fallible iterator), and one seat's
/// unreadable block must not end the startup of all. Unwinding out of a step
/// is safe as a crash at that point is: every move survives one.
async fn contained(
    step: impl Future<Output = Result<(), SeatStoreError>>,
) -> Result<(), SeatStoreError> {
    match std::panic::AssertUnwindSafe(step).catch_unwind().await {
        Ok(result) => result,
        Err(panic) => Err(SeatStoreError::Panicked(
            panic
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default(),
        )),
    }
}

/// Sync every directory from `path`'s parent up to `root`, so that the
/// entries leading to `path` survive a power loss.
async fn sync_ancestors(path: &Path, root: &Path) -> Result<(), SeatStoreError> {
    for dir in path.ancestors().skip(1) {
        sync_dir(dir).await?;
        if dir == root {
            break;
        }
    }
    Ok(())
}

async fn prepare_seat(
    seat: &SeatStorage,
    shared: &SharedStore,
    to: SeatStore,
) -> Result<(), SeatStoreError> {
    // A seat that never started, or whose directory a transfer removed, has
    // nothing to move; it gets its store at launch.
    if kind(&seat.root).await? == PathKind::Absent {
        return Ok(());
    }
    // A transfer removed this seat's guardian; the daemon could not delete
    // its partition then, because the seats host held the shared store.
    if kind(&seat.data).await? == PathKind::Absent {
        if seat.marker()? != SeatStoreMarker::PerSeat {
            seat.remove(shared).await?;
        }
        return Ok(());
    }
    seat.migrate(shared, to).await
}

/// Settle a seat whose move failed on the store that holds its data: its
/// per-seat store whenever `data/database` is a directory, which wins over
/// the marker, and otherwise the marker's authoritative store.
async fn put_back(seat: &SeatStorage, shared: &SharedStore) -> Result<(), SeatStoreError> {
    let back = if kind(&seat.database_path()).await? == PathKind::Dir {
        SeatStore::PerSeat
    } else {
        seat.marker()?.authoritative()
    };
    seat.migrate(shared, back).await
}

/// Delete the shared store, which no seat names, with the `seats/shared`
/// directory that holds it: its absence is what an operator checks before
/// a downgrade. Renamed away first, so a crash midway never leaves a
/// half-deleted store at its path for the next start to open.
async fn delete_shared_store(process: &SeatProcessConfig) -> Result<(), SeatStoreError> {
    let shared_dir = shared_dir(process);
    if kind(&shared_dir).await? != PathKind::Absent {
        let deleting = deleting_path(process);
        tokio::fs::rename(&shared_dir, &deleting)
            .await
            .map_err(|source| SeatStoreError::io("rename", shared_dir.clone(), source))?;
        sync_dir(&process.data_root.join("seats")).await?;
        remove_any(&deleting).await?;
        tracing::info!("Deleted the shared seat store: no seat uses it");
    }
    Ok(())
}

/// `seats/shared`, which holds the shared store and its lock and nothing
/// else.
fn shared_dir(process: &SeatProcessConfig) -> PathBuf {
    process.data_root.join("seats").join("shared")
}

/// Where `seats/shared` goes while it is deleted.
fn deleting_path(process: &SeatProcessConfig) -> PathBuf {
    process.data_root.join("seats").join("shared-deleting")
}

/// The marker of every seat directory whose marker is anything but
/// per-seat, whether or not the caller listed the seat.
async fn marked_seats(process: &SeatProcessConfig) -> Result<Vec<SeatStoreMarker>, SeatStoreError> {
    let seats_dir = process.data_root.join("seats");
    let mut entries = match tokio::fs::read_dir(&seats_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(SeatStoreError::io("list seats", seats_dir, source)),
    };
    let mut marked = Vec::new();
    loop {
        let entry = entries
            .next_entry()
            .await
            .map_err(|source| SeatStoreError::io("list seats", seats_dir.clone(), source))?;
        let Some(entry) = entry else {
            return Ok(marked);
        };
        let Some(seat_no) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let marker = SeatStorage::new(process, SeatNo(seat_no)).marker()?;
        if marker != SeatStoreMarker::PerSeat {
            marked.push(marker);
        }
    }
}

/// One settle or migration. Every durable effect goes through a method that
/// then calls the step hook, which only tests set: a crash can land after
/// any of them.
struct Run<'a> {
    seat: &'a SeatStorage,
    partition: Database,
    hook: Box<Hook<'a>>,
    batch_entries: usize,
}

type Hook<'a> = dyn FnMut(Step) -> Result<(), SeatStoreError> + Send + 'a;

/// Step hooks a test injects into every run of one seat, by its directory,
/// so that a failure lands inside [`prepare_seats`].
#[cfg(test)]
type InjectedHook =
    std::sync::Arc<std::sync::Mutex<dyn FnMut(Step) -> Result<(), SeatStoreError> + Send>>;

#[cfg(test)]
static INJECTED_HOOKS: std::sync::Mutex<Vec<(PathBuf, InjectedHook)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn inject_hook(
    seat: &SeatStorage,
    hook: impl FnMut(Step) -> Result<(), SeatStoreError> + Send + 'static,
) {
    INJECTED_HOOKS.lock().unwrap().push((
        seat.root.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(hook)),
    ));
}

#[cfg(test)]
fn injected_hook<'a>(seat: &SeatStorage) -> Box<Hook<'a>> {
    let injected = INJECTED_HOOKS
        .lock()
        .unwrap()
        .iter()
        .find(|(root, _)| *root == seat.root)
        .map(|(_, hook)| hook.clone());
    match injected {
        Some(hook) => Box::new(move |step| (hook.lock().unwrap())(step)),
        None => Box::new(|_| Ok(())),
    }
}

/// A durable effect of a settle or migration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    MarkerWritten,
    /// One write transaction of a copy or of clearing a partition.
    BatchWritten,
    FenceWritten,
    Swapped,
    Removed,
}

impl<'a> Run<'a> {
    fn new(seat: &'a SeatStorage, shared: &SharedStore) -> Self {
        #[cfg(test)]
        let hook: Box<Hook<'a>> = injected_hook(seat);
        #[cfg(not(test))]
        let hook: Box<Hook<'a>> = Box::new(|_| Ok(()));
        Self {
            seat,
            partition: shared.partition(seat.seat_no),
            hook,
            batch_entries: BATCH_ENTRIES,
        }
    }

    async fn settle(&mut self) -> Result<SeatStore, SeatStoreError> {
        self.remove_scratch().await?;
        let database = kind(&self.seat.database_path()).await?;
        match self.seat.marker()? {
            SeatStoreMarker::PerSeat => {
                if database == PathKind::File {
                    return Err(SeatStoreError::Inconsistent(
                        "per-seat seat has a fenced store",
                    ));
                }
                // A reverse migration that stopped before deleting its source.
                self.clear_partition().await?;
                Ok(SeatStore::PerSeat)
            }
            // Before its fence stood, a forward migration was interrupted or
            // an older release ran the seat from its per-seat store, which
            // may now be newer than the partition: the directory wins.
            SeatStoreMarker::Shared if database == PathKind::Dir => {
                self.back_to_per_seat().await?;
                Ok(SeatStore::PerSeat)
            }
            SeatStoreMarker::Shared => Ok(SeatStore::Shared),
            SeatStoreMarker::CopyingToShared => {
                self.move_to_shared().await?;
                Ok(self.seat.marker()?.authoritative())
            }
            SeatStoreMarker::CopyingToPerSeat => {
                self.move_to_per_seat().await?;
                Ok(SeatStore::PerSeat)
            }
        }
    }

    async fn migrate(&mut self, to: SeatStore) -> Result<(), SeatStoreError> {
        // A copy toward the other store is abandoned rather than finished,
        // so a copy that cannot finish (a full disk, an unreadable source)
        // is released by asking for the store that holds the data.
        let database = kind(&self.seat.database_path()).await?;
        match (self.seat.marker()?, to) {
            (SeatStoreMarker::CopyingToShared, SeatStore::PerSeat) => {
                return self.back_to_per_seat().await;
            }
            (SeatStoreMarker::CopyingToPerSeat, SeatStore::Shared) if database != PathKind::Dir => {
                self.write_marker(SeatStoreMarker::Shared).await?;
                return self.remove_scratch().await;
            }
            _ => {}
        }
        if self.settle().await? == to {
            return Ok(());
        }
        match to {
            SeatStore::Shared => self.move_to_shared().await,
            SeatStore::PerSeat => self.move_to_per_seat().await,
        }
    }

    /// Make the per-seat store at `data/database`, or its absence,
    /// authoritative, and clear the partition.
    async fn back_to_per_seat(&mut self) -> Result<(), SeatStoreError> {
        self.write_marker(SeatStoreMarker::PerSeat).await?;
        self.clear_partition().await
    }

    async fn move_to_shared(&mut self) -> Result<(), SeatStoreError> {
        let database = self.seat.database_path();
        match kind(&database).await? {
            PathKind::File => return Err(SeatStoreError::Inconsistent("per-seat store is fenced")),
            // A seat without a config yet: nothing was ever opened, so it
            // stays without a marker until its first open places it.
            PathKind::Absent => {
                if self.seat.marker()? != SeatStoreMarker::PerSeat {
                    self.write_marker(SeatStoreMarker::PerSeat).await?;
                }
                return Ok(());
            }
            PathKind::Dir => {}
        }
        // Checked before the first marker write, so a seat that cannot move
        // stays as it was.
        check_renames(&self.seat.data).await?;
        ensure_space(&self.seat.shared_dir(), dir_size(&database).await?).await?;
        self.write_marker(SeatStoreMarker::CopyingToShared).await?;
        self.clear_partition().await?;
        let source = open_per_seat(&database).await?;
        let partition = self.partition.clone();
        let copied = self.copy(&source, &partition).await?;
        drop(source);
        self.write_marker(SeatStoreMarker::Shared).await?;
        self.fence().await?;
        remove_synced(&self.seat.data.join(CHECKPOINTS_DIR), &mut *self.hook).await?;
        tracing::info!(
            seat_no = self.seat.seat_no.0,
            entries = copied.entries,
            "Seat store moved to the shared store"
        );
        Ok(())
    }

    async fn move_to_per_seat(&mut self) -> Result<(), SeatStoreError> {
        let database = self.seat.database_path();
        if self.seat.marker()? == SeatStoreMarker::Shared
            && kind(&database).await? == PathKind::File
        {
            check_renames(&self.seat.data).await?;
            ensure_space(&self.seat.data, partition_bytes(&self.partition).await?).await?;
        }
        self.write_marker(SeatStoreMarker::CopyingToPerSeat).await?;
        // The destination is the staging copy; a store at `database` is one
        // a crash left swapped in, or one an older release wrote, and wins.
        self.remove_scratch().await?;
        let copied = match kind(&database).await? {
            PathKind::Dir => Tally::default(),
            PathKind::File => {
                let staging = open_per_seat(&self.seat.staging_path()).await?;
                let partition = self.partition.clone();
                let copied = self.copy(&partition, &staging).await?;
                drop(staging);
                self.swap(&self.seat.staging_path(), &database).await?;
                copied
            }
            PathKind::Absent => {
                // Never opened since it became shared: there is nothing to
                // copy, and the partition must agree.
                if tally(&self.partition).await? != Tally::default() {
                    return Err(SeatStoreError::Inconsistent(
                        "shared seat without a fence has data in its partition",
                    ));
                }
                Tally::default()
            }
        };
        self.write_marker(SeatStoreMarker::PerSeat).await?;
        self.remove_scratch().await?;
        self.clear_partition().await?;
        tracing::info!(
            seat_no = self.seat.seat_no.0,
            entries = copied.entries,
            "Seat store moved to its per-seat store"
        );
        Ok(())
    }

    async fn write_marker(&mut self, marker: SeatStoreMarker) -> Result<(), SeatStoreError> {
        self.seat.write_marker(marker).await?;
        (self.hook)(Step::MarkerWritten)
    }

    /// Copy every pair of `source` into the empty `destination`, then compare
    /// the tally of what was read with a fresh read of the destination.
    async fn copy(
        &mut self,
        source: &Database,
        destination: &Database,
    ) -> Result<Tally, SeatStoreError> {
        let copied = copy(source, destination, self.batch_entries, &mut *self.hook).await?;
        let written = tally(destination).await?;
        if written != copied {
            return Err(SeatStoreError::Mismatch {
                source_tally: copied,
                destination: written,
            });
        }
        Ok(copied)
    }

    async fn clear_partition(&mut self) -> Result<(), SeatStoreError> {
        clear(&self.partition, self.batch_entries, &mut *self.hook).await
    }

    async fn fence(&mut self) -> Result<(), SeatStoreError> {
        fence(self.seat, &mut *self.hook).await
    }

    async fn swap(&mut self, a: &Path, b: &Path) -> Result<(), SeatStoreError> {
        exchange(a, b).await?;
        sync_dir(&self.seat.data).await?;
        (self.hook)(Step::Swapped)
    }

    /// Remove what a crash may have left of a migration's scratch paths: the
    /// staging store and its lock file (after a swap the staging path holds
    /// the old fence), and a fence not yet swapped in.
    async fn remove_scratch(&mut self) -> Result<(), SeatStoreError> {
        let staging = self.seat.staging_path();
        for path in [
            rocksdb_lock_path(&staging),
            staging,
            self.seat.data.join(FENCE_STAGING),
        ] {
            remove_synced(&path, &mut *self.hook).await?;
        }
        Ok(())
    }
}

/// Put the fence at `data/database`, never leaving that path empty: a
/// per-seat store there is swapped out in one step and then deleted.
async fn fence(seat: &SeatStorage, hook: &mut Hook<'_>) -> Result<(), SeatStoreError> {
    let database = seat.database_path();
    let staged = seat.data.join(FENCE_STAGING);
    remove_synced(&staged, hook).await?;
    write_synced(&staged, FENCE_CONTENTS.as_bytes()).await?;
    sync_dir(&seat.data).await?;
    hook(Step::FenceWritten)?;
    match kind(&database).await? {
        PathKind::File => {}
        PathKind::Absent => rename_noreplace(&staged, &database).await?,
        PathKind::Dir => exchange(&staged, &database).await?,
    }
    sync_dir(&seat.data).await?;
    hook(Step::Swapped)?;
    remove_synced(&staged, hook).await
}

/// Entry count and a digest over every key/value pair in key order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Tally {
    pub entries: u64,
    pub digest: [u8; 32],
}

#[derive(Default)]
struct TallyBuilder {
    entries: u64,
    hasher: Sha256,
}

impl TallyBuilder {
    fn add(&mut self, key: &[u8], value: &[u8]) {
        self.entries += 1;
        // Length-prefixed, so the pairs are unambiguous.
        self.hasher.update((key.len() as u64).to_be_bytes());
        self.hasher.update(key);
        self.hasher.update((value.len() as u64).to_be_bytes());
        self.hasher.update(value);
    }

    fn finish(self) -> Tally {
        if self.entries == 0 {
            return Tally::default();
        }
        Tally {
            entries: self.entries,
            digest: self.hasher.finalize().into(),
        }
    }
}

async fn tally(database: &Database) -> Result<Tally, SeatStoreError> {
    let mut tx = database.begin_transaction_nc().await;
    let mut pairs = tx.raw_find_by_prefix(&[]).await?;
    let mut tally = TallyBuilder::default();
    while let Some((key, value)) = pairs.next().await {
        tally.add(&key, &value);
    }
    Ok(tally.finish())
}

/// Copy every pair of `source` into the empty `destination`, in batches,
/// returning the tally of what was read.
async fn copy(
    source: &Database,
    destination: &Database,
    batch_entries: usize,
    hook: &mut Hook<'_>,
) -> Result<Tally, SeatStoreError> {
    let mut tx = source.begin_transaction_nc().await;
    let mut pairs = tx.raw_find_by_prefix(&[]).await?;
    let mut tally = TallyBuilder::default();
    let mut batch = Vec::new();
    let mut batch_bytes = 0;
    while let Some((key, value)) = pairs.next().await {
        tally.add(&key, &value);
        batch_bytes += key.len() + value.len();
        batch.push((key, value));
        if batch.len() >= batch_entries || batch_bytes >= BATCH_BYTES {
            write_batch(destination, &batch).await?;
            hook(Step::BatchWritten)?;
            batch.clear();
            batch_bytes = 0;
        }
    }
    if !batch.is_empty() {
        write_batch(destination, &batch).await?;
        hook(Step::BatchWritten)?;
    }
    Ok(tally.finish())
}

async fn write_batch(
    destination: &Database,
    batch: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), SeatStoreError> {
    let mut tx = destination.begin_transaction().await;
    for (key, value) in batch {
        if tx.raw_insert_bytes(key, value).await?.is_some() {
            return Err(SeatStoreError::Inconsistent(
                "copy destination was not empty",
            ));
        }
    }
    tx.commit_tx_result().await?;
    Ok(())
}

/// Delete every pair of `database` in batches. The keys come from one
/// snapshot, so the deletes never re-scan their own tombstones.
async fn clear(
    database: &Database,
    batch_entries: usize,
    hook: &mut Hook<'_>,
) -> Result<(), SeatStoreError> {
    let mut tx = database.begin_transaction_nc().await;
    let mut keys = tx.raw_find_by_prefix(&[]).await?.map(|(key, _)| key).fuse();
    let mut batch = Vec::new();
    loop {
        let key = keys.next().await;
        if let Some(key) = key {
            batch.push(key);
            if batch.len() < batch_entries {
                continue;
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        let mut write = database.begin_transaction().await;
        for key in batch.drain(..) {
            write.raw_remove_entry(&key).await?;
        }
        write.commit_tx_result().await?;
        hook(Step::BatchWritten)?;
    }
}

/// Open a per-seat store the way `fedimintd` does.
async fn open_per_seat(path: &Path) -> Result<Database, SeatStoreError> {
    let rocksdb = fedimint_rocksdb::RocksDb::build(path)
        .open()
        .await
        .map_err(|source| SeatStoreError::Open {
            path: path.to_owned(),
            source,
        })?;
    Ok(Database::new(rocksdb, ModuleRegistry::default()))
}

/// `fedimint-db-locked`'s lock file beside a RocksDB at `path`.
fn rocksdb_lock_path(path: &Path) -> PathBuf {
    path.with_extension("db.lock")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PathKind {
    Absent,
    File,
    Dir,
}

async fn kind(path: &Path) -> Result<PathKind, SeatStoreError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_dir() => Ok(PathKind::Dir),
        Ok(meta) if meta.is_file() => Ok(PathKind::File),
        Ok(_) => Err(SeatStoreError::Inconsistent(
            "store path is neither a file nor a directory",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(PathKind::Absent),
        Err(source) => Err(SeatStoreError::io("inspect", path.to_owned(), source)),
    }
}

async fn remove_any(path: &Path) -> Result<(), SeatStoreError> {
    let removed = match kind(path).await? {
        PathKind::Absent => return Ok(()),
        PathKind::File => tokio::fs::remove_file(path).await,
        PathKind::Dir => tokio::fs::remove_dir_all(path).await,
    };
    removed.map_err(|source| SeatStoreError::io("remove", path.to_owned(), source))
}

/// Remove `path` if present, durably, as one step.
async fn remove_synced(path: &Path, hook: &mut Hook<'_>) -> Result<(), SeatStoreError> {
    if kind(path).await? == PathKind::Absent {
        return Ok(());
    }
    remove_any(path).await?;
    if let Some(parent) = path.parent() {
        sync_dir(parent).await?;
    }
    hook(Step::Removed)
}

async fn write_synced(path: &Path, contents: &[u8]) -> Result<(), SeatStoreError> {
    use tokio::io::AsyncWriteExt as _;
    let write = async {
        let mut file = tokio::fs::File::create(path).await?;
        file.write_all(contents).await?;
        file.sync_all().await
    };
    write
        .await
        .map_err(|source| SeatStoreError::io("write", path.to_owned(), source))
}

async fn sync_dir(path: &Path) -> Result<(), SeatStoreError> {
    crate::backup::sync_directory(path)
        .await
        .map_err(|source| SeatStoreError::io("sync directory", path.to_owned(), source))
}

/// Check that `dir`'s filesystem supports the two renames the fence needs,
/// on a scratch file and directory, as the fence swaps a file with a store
/// directory: NFS, most FUSE filesystems and ZFS before 2.2 refuse
/// `RENAME_EXCHANGE`.
async fn check_renames(dir: &Path) -> Result<(), SeatStoreError> {
    let [file, directory] = PROBE_FILES.map(|name| dir.join(name));
    let probe = async {
        for path in [&file, &directory] {
            remove_any(path).await?;
        }
        write_synced(&file, b"probe").await?;
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|source| SeatStoreError::io("create", directory.clone(), source))?;
        // Now `file` is the directory and `directory` the file.
        exchange(&file, &directory).await?;
        remove_any(&directory).await?;
        rename_noreplace(&file, &directory).await
    };
    let probed = probe.await;
    for path in [&file, &directory] {
        remove_any(path).await?;
    }
    probed.map_err(|error| SeatStoreError::Unsupported {
        path: dir.to_owned(),
        error: Box::new(error),
    })
}

/// Fail unless `dir`'s filesystem has room to write `bytes` of data.
async fn ensure_space(dir: &Path, bytes: u64) -> Result<(), SeatStoreError> {
    let owned = dir.to_owned();
    let stat = tokio::task::spawn_blocking(move || rustix::fs::statvfs(&owned))
        .await
        .map_err(|err| SeatStoreError::io("statvfs", dir.to_owned(), io::Error::other(err)))?
        .map_err(|errno| SeatStoreError::io("statvfs", dir.to_owned(), errno.into()))?;
    let available = stat.f_bavail.saturating_mul(stat.f_frsize);
    let needed = bytes.saturating_mul(2).saturating_add(SPACE_MARGIN);
    if available < needed {
        return Err(SeatStoreError::NoSpace {
            path: dir.to_owned(),
            needed,
            available,
        });
    }
    Ok(())
}

/// Bytes of every file under `path`.
async fn dir_size(path: &Path) -> Result<u64, SeatStoreError> {
    fn walk(path: &Path) -> io::Result<u64> {
        let mut total = 0;
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            total += if meta.is_dir() {
                walk(&entry.path())?
            } else {
                meta.len()
            };
        }
        Ok(total)
    }
    let owned = path.to_owned();
    tokio::task::spawn_blocking(move || walk(&owned))
        .await
        .map_err(|err| SeatStoreError::io("measure", path.to_owned(), io::Error::other(err)))?
        .map_err(|source| SeatStoreError::io("measure", path.to_owned(), source))
}

/// Key and value bytes of every pair in `partition`.
async fn partition_bytes(partition: &Database) -> Result<u64, SeatStoreError> {
    let mut tx = partition.begin_transaction_nc().await;
    let mut pairs = tx.raw_find_by_prefix(&[]).await?;
    let mut bytes = 0_u64;
    while let Some((key, value)) = pairs.next().await {
        bytes += (key.len() + value.len()) as u64;
    }
    Ok(bytes)
}

/// Swap two paths in one step (`renameat2(RENAME_EXCHANGE)`), so neither
/// name is ever missing.
async fn exchange(a: &Path, b: &Path) -> Result<(), SeatStoreError> {
    rename_with(a, b, rustix::fs::RenameFlags::EXCHANGE).await
}

async fn rename_noreplace(from: &Path, to: &Path) -> Result<(), SeatStoreError> {
    rename_with(from, to, rustix::fs::RenameFlags::NOREPLACE).await
}

async fn rename_with(
    from: &Path,
    to: &Path,
    flags: rustix::fs::RenameFlags,
) -> Result<(), SeatStoreError> {
    let (owned_from, owned_to) = (from.to_owned(), to.to_owned());
    tokio::task::spawn_blocking(move || {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &owned_from,
            rustix::fs::CWD,
            &owned_to,
            flags,
        )
    })
    .await
    .map_err(|err| SeatStoreError::io("rename", from.to_owned(), io::Error::other(err)))?
    .map_err(|errno| SeatStoreError::io("rename", from.to_owned(), errno.into()))
}

#[derive(Debug, thiserror::Error)]
pub enum SeatStoreError {
    #[error("{action} {}: {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("open per-seat store {}: {source}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: fedimint_rocksdb::RocksDbOpenError,
    },
    #[error("seat store database: {0}")]
    Database(#[from] DatabaseError),
    /// The filesystem lacks the atomic renames the fence needs.
    #[error("{} cannot hold a fenced seat: {error}", path.display())]
    Unsupported {
        path: PathBuf,
        error: Box<SeatStoreError>,
    },
    #[error("{} has {available} bytes free; moving the seat needs {needed}", path.display())]
    NoSpace {
        path: PathBuf,
        needed: u64,
        available: u64,
    },
    /// A step panicked, as a RocksDB scan does on a read error.
    #[error("seat store step panicked: {0}")]
    Panicked(String),
    #[error("unknown seat store marker {0:?}")]
    UnknownMarker(String),
    /// The layout on disk contradicts the marker, or a copy found its
    /// destination occupied. Nothing is changed; an operator must look.
    #[error("seat store inconsistent: {0}")]
    Inconsistent(&'static str),
    #[error("seat store copy does not match its source ({} of {} entries)", destination.entries, source_tally.entries)]
    Mismatch {
        source_tally: Tally,
        destination: Tally,
    },
    /// A crash a test injected after a step.
    #[cfg(test)]
    #[error("injected crash")]
    Injected,
}

impl SeatStoreError {
    fn io(action: &'static str, path: PathBuf, source: io::Error) -> Self {
        Self::Io {
            action,
            path,
            source,
        }
    }
}

#[cfg(test)]
#[path = "../tests/seat_store.rs"]
mod tests;
