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

use std::io;
use std::path::{Path, PathBuf};

use fedimint_core::db::{Database, DatabaseError, IDatabaseTransactionOpsCore as _};
use fedimint_core::module::registry::ModuleRegistry;
use fedimint_server::config::io::DB_FILE;
use futures::StreamExt as _;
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
    /// from `runtime`. Every seat was settled on `runtime` at startup
    /// ([`prepare_seats`]), except one created since: a seat without a
    /// per-seat store yet moves to the shared store by its marker alone,
    /// since there is nothing to copy. Anything else keeps its store until
    /// the next startup moves it.
    pub async fn store_for_launch(&self, runtime: SeatStore) -> Result<SeatStore, SeatStoreError> {
        match self.marker()? {
            SeatStoreMarker::PerSeat
                if runtime == SeatStore::Shared
                    && kind(&self.database_path()).await? == PathKind::Absent =>
            {
                self.write_marker(SeatStoreMarker::Shared).await?;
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
    /// that an older MG never starts this seat on an empty per-seat store.
    pub async fn open_shared(&self, shared: &SharedStore) -> Result<Database, SeatStoreError> {
        if self.marker()? != SeatStoreMarker::Shared {
            return Err(SeatStoreError::Inconsistent(
                "seat is not settled on the shared store",
            ));
        }
        match kind(&self.database_path()).await? {
            PathKind::File => {}
            PathKind::Absent => fence(self, &mut |_| Ok(())).await?,
            PathKind::Dir => {
                return Err(SeatStoreError::Inconsistent(
                    "shared seat still has a per-seat store; settle it first",
                ));
            }
        }
        Ok(shared.partition(self.seat_no))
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
    process.data_root.join("seats").join("shared").join(DB_FILE)
}

/// Move every stopped seat in `seats` to `to`, finishing whatever a crash
/// interrupted, before any seat starts. Opens the shared store only if
/// something is or was in it, and closes it before returning: the seats
/// host opens it itself. Once no seat directory names the shared store, the
/// shared store holds nothing authoritative and is deleted.
pub async fn prepare_seats(
    process: &SeatProcessConfig,
    seats: &[SeatNo],
    to: SeatStore,
) -> Result<(), SeatStoreError> {
    let shared_path = shared_database_path(process);
    if kind(&shared_path).await? == PathKind::Absent {
        // Opening would create it empty: a seat whose data it holds would
        // then move or run from nothing.
        if marked_seats(process)
            .await?
            .iter()
            .any(|marker| marker.authoritative() == SeatStore::Shared)
        {
            return Err(SeatStoreError::Inconsistent(
                "a seat's data is in a shared store that does not exist",
            ));
        }
        if to == SeatStore::PerSeat {
            return Ok(());
        }
    }
    {
        let shared = SharedStore::new(open_per_seat(&shared_path).await?);
        for &seat_no in seats {
            let seat = SeatStorage::new(process, seat_no);
            // A seat that never started, or whose directory a transfer
            // removed, has nothing to move; it gets its store at launch.
            if kind(&seat.root).await? == PathKind::Absent {
                continue;
            }
            // A transfer removed this seat's guardian; the daemon could not
            // delete its partition then, because the seats host held the
            // shared store.
            if kind(&seat.data).await? == PathKind::Absent {
                if seat.marker()? != SeatStoreMarker::PerSeat {
                    seat.remove(&shared).await?;
                }
                continue;
            }
            seat.migrate(&shared, to).await?;
        }
    }
    if to == SeatStore::PerSeat && marked_seats(process).await?.is_empty() {
        remove_any(&shared_path).await?;
        remove_any(&rocksdb_lock_path(&shared_path)).await?;
        tracing::info!("Deleted the shared seat store: no seat uses it");
    }
    Ok(())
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
        Self {
            seat,
            partition: shared.partition(seat.seat_no),
            hook: Box::new(|_| Ok(())),
            batch_entries: BATCH_ENTRIES,
        }
    }

    async fn settle(&mut self) -> Result<SeatStore, SeatStoreError> {
        self.remove_scratch().await?;
        match self.seat.marker()? {
            SeatStoreMarker::PerSeat => {
                if kind(&self.seat.database_path()).await? == PathKind::File {
                    return Err(SeatStoreError::Inconsistent(
                        "per-seat seat has a fenced store",
                    ));
                }
                // A reverse migration that stopped before deleting its source.
                self.clear_partition().await?;
                Ok(SeatStore::PerSeat)
            }
            SeatStoreMarker::Shared => {
                // A forward migration that stopped before deleting its source.
                if kind(&self.seat.database_path()).await? == PathKind::Dir {
                    self.fence().await?;
                }
                Ok(SeatStore::Shared)
            }
            SeatStoreMarker::CopyingToShared => {
                self.move_to_shared().await?;
                Ok(SeatStore::Shared)
            }
            SeatStoreMarker::CopyingToPerSeat => {
                self.move_to_per_seat().await?;
                Ok(SeatStore::PerSeat)
            }
        }
    }

    async fn migrate(&mut self, to: SeatStore) -> Result<(), SeatStoreError> {
        if self.settle().await? == to {
            return Ok(());
        }
        match to {
            SeatStore::Shared => self.move_to_shared().await,
            SeatStore::PerSeat => self.move_to_per_seat().await,
        }
    }

    async fn move_to_shared(&mut self) -> Result<(), SeatStoreError> {
        let source_kind = kind(&self.seat.database_path()).await?;
        if source_kind == PathKind::File {
            return Err(SeatStoreError::Inconsistent("per-seat store is fenced"));
        }
        self.write_marker(SeatStoreMarker::CopyingToShared).await?;
        self.clear_partition().await?;
        let copied = if source_kind == PathKind::Dir {
            let source = open_per_seat(&self.seat.database_path()).await?;
            let partition = self.partition.clone();
            self.copy(&source, &partition).await?
        } else {
            // A seat without a config yet: nothing was ever opened.
            Tally::default()
        };
        self.write_marker(SeatStoreMarker::Shared).await?;
        if source_kind == PathKind::Dir {
            self.fence().await?;
        }
        tracing::info!(
            seat_no = self.seat.seat_no.0,
            entries = copied.entries,
            "Seat store moved to the shared store"
        );
        Ok(())
    }

    async fn move_to_per_seat(&mut self) -> Result<(), SeatStoreError> {
        self.write_marker(SeatStoreMarker::CopyingToPerSeat).await?;
        // The destination is the staging copy and, if a crash came after it
        // was swapped in, `database` itself.
        self.remove_scratch().await?;
        let database = self.seat.database_path();
        if kind(&database).await? == PathKind::Dir {
            self.fence().await?;
        }
        let copied = if kind(&database).await? == PathKind::File {
            let staging = open_per_seat(&self.seat.staging_path()).await?;
            let partition = self.partition.clone();
            let copied = self.copy(&partition, &staging).await?;
            drop(staging);
            self.swap(&self.seat.staging_path(), &database).await?;
            copied
        } else {
            // Never opened since it became shared: there is nothing to copy,
            // and the partition must agree.
            if tally(&self.partition).await? != Tally::default() {
                return Err(SeatStoreError::Inconsistent(
                    "shared seat without a fence has data in its partition",
                ));
            }
            Tally::default()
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
