use std::collections::BTreeMap;

use super::*;
use crate::seat_process::BitcoinBackend;

type Pairs = BTreeMap<Vec<u8>, Vec<u8>>;

fn process(root: &Path) -> SeatProcessConfig {
    SeatProcessConfig {
        data_root: root.to_owned(),
        fedimintd: "/unused".into(),
        bitcoin_network: bitcoin::Network::Regtest,
        bitcoin_backend: BitcoinBackend::Esplora("http://127.0.0.1:1".parse().unwrap()),
        iroh_dns: "https://dns.iroh.link/pkarr".parse().unwrap(),
    }
}

async fn open_shared(root: &Path) -> (Database, SharedStore) {
    let global = open_per_seat(&root.join("seats/shared/database"))
        .await
        .unwrap();
    let shared = SharedStore::new(global.clone());
    (global, shared)
}

/// Pairs that a prefix or ordering mistake would mangle: an empty value, a
/// key that looks like a seat partition, keys around 0x00 and 0xFF, and
/// one value large enough to span RocksDB blocks.
fn seed(salt: u8) -> Pairs {
    let mut pairs = Pairs::new();
    pairs.insert(vec![0x00], vec![salt]);
    pairs.insert(vec![0x00, 0x00], Vec::new());
    pairs.insert(vec![0x01, salt], vec![1, 2, 3]);
    pairs.insert(vec![0xF0, 0, 0, 0, 2, salt], b"looks like seat 2".to_vec());
    pairs.insert(vec![0xFF, 0xFF, 0xFF], vec![0xEE; 70_000]);
    for i in 0..5_u8 {
        pairs.insert(vec![0x10, i], vec![salt, i]);
    }
    pairs
}

async fn write_pairs(database: &Database, pairs: &Pairs) {
    let mut tx = database.begin_transaction().await;
    for (key, value) in pairs {
        tx.raw_insert_bytes(key, value).await.unwrap();
    }
    tx.commit_tx_result().await.unwrap();
}

async fn read_pairs(database: &Database) -> Pairs {
    let mut tx = database.begin_transaction_nc().await;
    tx.raw_find_by_prefix(&[]).await.unwrap().collect().await
}

/// Give a seat a per-seat store holding `pairs`, as an existing seat has.
async fn seed_per_seat(seat: &SeatStorage, pairs: &Pairs) {
    let database = open_per_seat(&seat.database_path()).await.unwrap();
    write_pairs(&database, pairs).await;
}

/// The per-seat store's pairs, opened as `fedimintd` would.
async fn per_seat_pairs(seat: &SeatStorage) -> Pairs {
    assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Dir);
    read_pairs(&open_per_seat(&seat.database_path()).await.unwrap()).await
}

fn partition_prefix(seat_no: u32) -> Vec<u8> {
    let mut prefix = vec![0xF0];
    prefix.extend_from_slice(&seat_no.to_be_bytes());
    prefix
}

/// Migrate to `to`, or settle, with a hook that fails at its `crash_at`th
/// call. Returns the steps taken and whether the run crashed.
async fn crash_run(
    seat: &SeatStorage,
    shared: &SharedStore,
    crash_at: usize,
    batch_entries: usize,
    to: Option<SeatStore>,
) -> (Vec<Step>, bool) {
    let steps = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = steps.clone();
    let mut run = Run::new(seat, shared);
    run.batch_entries = batch_entries;
    run.hook = Box::new(move |step| {
        let mut seen = seen.lock().unwrap();
        seen.push(step);
        if seen.len() == crash_at + 1 {
            return Err(SeatStoreError::Injected);
        }
        Ok(())
    });
    let result = match to {
        Some(to) => run.migrate(to).await,
        None => run.settle().await.map(drop),
    };
    let steps = steps.lock().unwrap().clone();
    match result {
        Err(SeatStoreError::Injected) => (steps, true),
        Ok(()) => {
            assert!(steps.len() <= crash_at, "hook failed but the run succeeded");
            (steps, false)
        }
        Err(err) => panic!("unexpected error after {steps:?}: {err:#}"),
    }
}

/// The state every crash may leave: the marker's authoritative store holds
/// exactly `pairs`.
async fn assert_authoritative_holds(seat: &SeatStorage, shared: &SharedStore, pairs: &Pairs) {
    match seat.marker().unwrap().authoritative() {
        SeatStore::PerSeat => assert_eq!(&per_seat_pairs(seat).await, pairs),
        SeatStore::Shared => assert_eq!(&read_pairs(&shared.partition(seat.seat_no)).await, pairs),
    }
}

/// The state after a settle: one store, holding exactly `pairs`, and
/// nothing of the other or of the migration's scratch paths.
async fn assert_settled_on(seat: &SeatStorage, global: &Database, store: SeatStore, pairs: &Pairs) {
    let shared = SharedStore::new(global.clone());
    let partition = read_pairs(&shared.partition(seat.seat_no)).await;
    match store {
        SeatStore::PerSeat => {
            assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
            assert_eq!(&per_seat_pairs(seat).await, pairs);
            assert_eq!(partition, Pairs::new());
        }
        SeatStore::Shared => {
            assert_eq!(seat.marker().unwrap(), SeatStoreMarker::Shared);
            assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::File);
            assert_eq!(&partition, pairs);
        }
    }
    for scratch in [STAGING_DIR, FENCE_STAGING, "database-staging.db.lock"] {
        assert_eq!(
            kind(&seat.data.join(scratch)).await.unwrap(),
            PathKind::Absent,
            "{scratch} left behind"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn round_trip_preserves_every_pair_and_lays_out_the_partition() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(7));
    assert_eq!(seat.root, root.path().join("seats/7"));
    let pairs = seed(7);
    seed_per_seat(&seat, &pairs).await;
    let (global, shared) = open_shared(root.path()).await;

    seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::Shared, &pairs).await;
    assert_eq!(
        std::fs::read_to_string(seat.marker_path()).unwrap(),
        "shared\n"
    );
    // The shared store holds the pairs under [0xF0, seat_no as u32 BE] and
    // nothing else.
    let expected: Pairs = pairs
        .iter()
        .map(|(key, value)| ([partition_prefix(7), key.clone()].concat(), value.clone()))
        .collect();
    assert_eq!(read_pairs(&global).await, expected);

    seat.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::PerSeat, &pairs).await;
    assert_eq!(read_pairs(&global).await, Pairs::new());

    // Settling a settled seat, and migrating to where it is, change nothing.
    assert_eq!(seat.settle(&shared).await.unwrap(), SeatStore::PerSeat);
    seat.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::PerSeat, &pairs).await;
}

/// An MG release before the shared store opens `data/database` with
/// `fedimintd`'s own RocksDB open; after a forward migration that must fail
/// rather than create an empty store.
#[tokio::test(flavor = "multi_thread")]
async fn fence_fails_fedimintd_database_open() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(0));
    seed_per_seat(&seat, &seed(0)).await;
    let (_global, shared) = open_shared(root.path()).await;
    seat.migrate(&shared, SeatStore::Shared).await.unwrap();

    let data_dir = seat.data.clone();
    // Exactly `fedimintd::open_server_database`.
    let opened = fedimint_rocksdb::RocksDb::build(data_dir.join(DB_FILE))
        .open()
        .await;
    // RocksDB's own create_dir_all of the store path finds the file.
    let err = opened.expect_err("a fenced store must not open");
    assert!(err.to_string().contains("File exists"), "{err}");
    assert!(
        fedimint_rocksdb::RocksDbReadOnly::open_read_only(data_dir.join(DB_FILE))
            .await
            .is_err()
    );
    // The failed open left the fence as it was.
    assert_eq!(
        std::fs::read_to_string(data_dir.join(DB_FILE)).unwrap(),
        FENCE_CONTENTS
    );
}

/// A crash after any durable step, and another after any step of the
/// recovery, leaves the marker's store holding the seat's data; a clean
/// settle then finishes the migration.
async fn crash_at_every_step(to: SeatStore, expected_steps: &'static [Step]) {
    // The crashes share nothing, and each opens many databases: run them at
    // the same time.
    let mut runs = tokio::task::JoinSet::new();
    for crash_at in 0..=expected_steps.len() {
        runs.spawn(crash_at_step(to, expected_steps, crash_at));
    }
    let recovery_crashes: usize = runs.join_all().await.into_iter().sum();
    assert!(recovery_crashes > expected_steps.len());
}

/// Returns how many crashes of the recovery it went through.
async fn crash_at_step(to: SeatStore, expected_steps: &[Step], crash_at: usize) -> usize {
    let pairs = seed(3);
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(3));
    seed_per_seat(&seat, &pairs).await;
    let (global, shared) = open_shared(root.path()).await;
    if to == SeatStore::PerSeat {
        seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    }
    let (steps, crashed) = crash_run(&seat, &shared, crash_at, 3, Some(to)).await;
    if !crashed {
        // Only past the last step does the run finish, and then it took
        // exactly these steps.
        assert_eq!(crash_at, expected_steps.len());
        assert_eq!(steps, expected_steps);
        assert_settled_on(&seat, &global, to, &pairs).await;
        return 0;
    }
    assert_eq!(steps, expected_steps[..=crash_at]);
    assert_authoritative_holds(&seat, &shared, &pairs).await;

    // Crash again at every step of the recovery, which the next startup
    // runs by asking for the same store again.
    let mut recovery_crashes = 0;
    loop {
        let (_, crashed) = crash_run(&seat, &shared, recovery_crashes, 3, Some(to)).await;
        if !crashed {
            break;
        }
        recovery_crashes += 1;
        assert_authoritative_holds(&seat, &shared, &pairs).await;
    }
    assert_settled_on(&seat, &global, to, &pairs).await;
    let (steps, _) = crash_run(&seat, &shared, 0, 3, None).await;
    assert_eq!(steps, [], "a settled seat takes no steps");
    recovery_crashes
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_migration_survives_a_crash_at_every_step() {
    use Step::*;
    // 10 pairs in batches of 3: four write transactions.
    crash_at_every_step(
        SeatStore::Shared,
        &[
            MarkerWritten,
            BatchWritten,
            BatchWritten,
            BatchWritten,
            BatchWritten,
            MarkerWritten,
            FenceWritten,
            Swapped,
            Removed,
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reverse_migration_survives_a_crash_at_every_step() {
    use Step::*;
    crash_at_every_step(
        SeatStore::PerSeat,
        &[
            MarkerWritten,
            BatchWritten,
            BatchWritten,
            BatchWritten,
            BatchWritten,
            Swapped,
            MarkerWritten,
            // The staging lock file, then the old fence at the staging path.
            Removed,
            Removed,
            BatchWritten,
            BatchWritten,
            BatchWritten,
            BatchWritten,
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn large_store_copies_in_byte_bounded_batches() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(1));
    // 20 000 pairs of an 8-byte key and a 1 KiB value: 20 MiB. A batch closes
    // once it holds 4 MiB, at 4 MiB / 1032 B rounded up = 4065 pairs, before
    // the 4096-pair limit, so the copy takes ceil(20 000 / 4065) = 5 batches.
    let pairs: Pairs = (0..20_000_u64)
        .map(|i| (i.to_be_bytes().to_vec(), vec![(i % 251) as u8; 1024]))
        .collect();
    let database = open_per_seat(&seat.database_path()).await.unwrap();
    for chunk in pairs.iter().collect::<Vec<_>>().chunks(2000) {
        write_pairs(
            &database,
            &chunk
                .iter()
                .map(|(k, v)| ((*k).clone(), (*v).clone()))
                .collect(),
        )
        .await;
    }
    drop(database);
    let (global, shared) = open_shared(root.path()).await;

    let source = open_per_seat(&seat.database_path()).await.unwrap();
    let mut batches = 0;
    let copied = copy(
        &source,
        &shared.partition(seat.seat_no),
        BATCH_ENTRIES,
        &mut |step| {
            assert_eq!(step, Step::BatchWritten);
            batches += 1;
            Ok(())
        },
    )
    .await
    .unwrap();
    drop(source);
    assert_eq!(batches, 5);
    assert_eq!(copied.entries, 20_000);
    clear(&shared.partition(seat.seat_no), BATCH_ENTRIES, &mut |_| {
        Ok(())
    })
    .await
    .unwrap();

    seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::Shared, &pairs).await;
    seat.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::PerSeat, &pairs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn seats_in_one_shared_store_see_only_their_own_pairs() {
    let root = tempfile::tempdir().unwrap();
    // 1 and 256 differ only in which byte is set: a little-endian or
    // variable-width prefix would confuse them.
    let one = SeatStorage::new(&process(root.path()), SeatNo(1));
    let other = SeatStorage::new(&process(root.path()), SeatNo(256));
    // The same keys with different values.
    let (one_pairs, other_pairs) = (seed(1), seed(2));
    assert_eq!(
        one_pairs
            .keys()
            .filter(|key| other_pairs.contains_key(*key))
            .count(),
        8
    );
    seed_per_seat(&one, &one_pairs).await;
    seed_per_seat(&other, &other_pairs).await;
    let (global, shared) = open_shared(root.path()).await;

    one.migrate(&shared, SeatStore::Shared).await.unwrap();
    other.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_eq!(read_pairs(&shared.partition(one.seat_no)).await, one_pairs);
    assert_eq!(
        read_pairs(&shared.partition(other.seat_no)).await,
        other_pairs
    );

    // Moving one back, and removing the other, leaves the rest alone.
    one.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_settled_on(&one, &global, SeatStore::PerSeat, &one_pairs).await;
    assert_settled_on(&other, &global, SeatStore::Shared, &other_pairs).await;
    other.remove(&shared).await.unwrap();
    assert_eq!(read_pairs(&global).await, Pairs::new());
    assert_eq!(other.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(per_seat_pairs(&one).await, one_pairs);
}

/// A seat created under the shared runtime has no per-seat store until
/// `fedimintd` opens its partition, which fences it first.
#[tokio::test(flavor = "multi_thread")]
async fn new_shared_seat_is_fenced_at_first_open_and_moves_back_empty() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(4));
    let (global, shared) = open_shared(root.path()).await;
    std::fs::create_dir_all(&seat.data).unwrap();
    assert_eq!(
        seat.store_for_launch(SeatStore::PerSeat).await.unwrap(),
        SeatStore::PerSeat
    );
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(
        seat.store_for_launch(SeatStore::Shared).await.unwrap(),
        SeatStore::Shared
    );
    // Unplaced until its first open: no marker, no fence.
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert!(!seat.marker_path().exists());

    // Before any open, moving it either way creates nothing.
    for to in [SeatStore::PerSeat, SeatStore::Shared] {
        seat.migrate(&shared, to).await.unwrap();
        assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
        assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Absent);
    }
    // No probe file is left behind.
    assert_eq!(std::fs::read_dir(&seat.data).unwrap().count(), 0);

    let pairs = seed(4);
    write_pairs(&seat.open_shared(&shared).await.unwrap(), &pairs).await;
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::Shared);
    assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::File);
    seat.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::PerSeat, &pairs).await;
    assert!(seat.open_shared(&shared).await.is_err());
    // A seat with a per-seat store waits for the next startup to move.
    assert_eq!(
        seat.store_for_launch(SeatStore::Shared).await.unwrap(),
        SeatStore::PerSeat
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prepare_seats_moves_every_seat_and_deletes_an_unused_shared_store() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let formed = SeatStorage::new(&process, SeatNo(0));
    let fresh = SeatStorage::new(&process, SeatNo(1));
    let pairs = seed(9);
    seed_per_seat(&formed, &pairs).await;
    std::fs::create_dir_all(&fresh.data).unwrap();
    let seats = [SeatNo(0), SeatNo(1)];
    let shared_path = shared_database_path(&process);
    assert_eq!(shared_path, root.path().join("seats/shared/database"));

    // Per-process with nothing shared: the shared store is never created.
    prepare_seats(&process, &seats, SeatStore::PerSeat)
        .await
        .unwrap();
    assert!(!shared_path.exists());

    prepare_seats(&process, &seats, SeatStore::Shared)
        .await
        .unwrap();
    assert_eq!(formed.marker().unwrap(), SeatStoreMarker::Shared);
    // Placed at its first open, not before.
    assert_eq!(fresh.marker().unwrap(), SeatStoreMarker::PerSeat);
    // The store is closed again: it opens, and holds the formed seat.
    {
        let (global, _shared) = open_shared(root.path()).await;
        assert_settled_on(&formed, &global, SeatStore::Shared, &pairs).await;
    }

    // A shared seat the caller does not list keeps the store alive.
    let unlisted = SeatStorage::new(&process, SeatNo(2));
    std::fs::create_dir_all(&unlisted.data).unwrap();
    unlisted
        .write_marker(SeatStoreMarker::Shared)
        .await
        .unwrap();
    prepare_seats(&process, &seats, SeatStore::PerSeat)
        .await
        .unwrap();
    assert_eq!(per_seat_pairs(&formed).await, pairs);
    assert_eq!(fresh.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert!(shared_path.exists());

    prepare_seats(
        &process,
        &[SeatNo(0), SeatNo(1), SeatNo(2)],
        SeatStore::PerSeat,
    )
    .await
    .unwrap();
    assert!(!root.path().join("seats/shared").exists());
    assert_eq!(per_seat_pairs(&formed).await, pairs);
}

/// A transfer deletes a shared seat's data directory while the seats host
/// holds the shared store; the next startup deletes its partition.
#[tokio::test(flavor = "multi_thread")]
async fn prepare_seats_deletes_the_partition_of_a_removed_seat() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let moved = SeatStorage::new(&process, SeatNo(0));
    let kept = SeatStorage::new(&process, SeatNo(1));
    seed_per_seat(&moved, &seed(0)).await;
    seed_per_seat(&kept, &seed(1)).await;
    let seats = [SeatNo(0), SeatNo(1)];
    prepare_seats(&process, &seats, SeatStore::Shared)
        .await
        .unwrap();
    std::fs::remove_dir_all(&moved.data).unwrap();

    prepare_seats(&process, &seats, SeatStore::Shared)
        .await
        .unwrap();
    assert_eq!(moved.marker().unwrap(), SeatStoreMarker::PerSeat);
    let (global, shared) = open_shared(root.path()).await;
    assert_eq!(
        read_pairs(&shared.partition(moved.seat_no)).await,
        Pairs::new()
    );
    assert_settled_on(&kept, &global, SeatStore::Shared, &seed(1)).await;
}

/// A seat whose data is in the shared store, with no shared store on disk:
/// opening it would create an empty one to run or copy from.
#[tokio::test(flavor = "multi_thread")]
async fn prepare_seats_refuses_a_missing_shared_store() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let seat = SeatStorage::new(&process, SeatNo(0));
    std::fs::create_dir_all(&seat.data).unwrap();
    std::fs::write(seat.database_path(), FENCE_CONTENTS).unwrap();
    seat.write_marker(SeatStoreMarker::Shared).await.unwrap();
    for to in [SeatStore::PerSeat, SeatStore::Shared] {
        assert!(matches!(
            prepare_seats(&process, &[SeatNo(0)], to).await,
            Err(SeatStoreError::Inconsistent(_))
        ));
    }
    assert!(!shared_database_path(&process).exists());
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::Shared);
}

#[tokio::test(flavor = "multi_thread")]
async fn contradictory_layout_is_refused_untouched() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(5));
    let (_global, shared) = open_shared(root.path()).await;
    // A fence with no marker: the marker was lost, and the data is in the
    // shared store. Per-seat would run the seat from nothing.
    std::fs::create_dir_all(&seat.data).unwrap();
    std::fs::write(seat.database_path(), FENCE_CONTENTS).unwrap();
    assert!(matches!(
        seat.settle(&shared).await,
        Err(SeatStoreError::Inconsistent(_))
    ));
    std::fs::write(seat.marker_path(), "sharded\n").unwrap();
    assert!(matches!(
        seat.marker(),
        Err(SeatStoreError::UnknownMarker(_))
    ));
}

/// Old seat data an older release may have written: the seed plus a pair
/// only a run after the copy could add.
fn newer(salt: u8) -> Pairs {
    let mut pairs = seed(salt);
    pairs.insert(b"written after the copy".to_vec(), vec![salt]);
    pairs
}

/// Crash a migration to `to` right after its `crash_at`th step, then let an
/// older release run the seat from its unfenced per-seat store before the
/// next startup migrates again: the newer per-seat store wins, and the seat
/// ends on `to` with it.
async fn older_release_runs_after_crash(to: SeatStore, crash_at: usize, expect_dir: bool) {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(6));
    seed_per_seat(&seat, &seed(6)).await;
    let (global, shared) = open_shared(root.path()).await;
    if to == SeatStore::PerSeat {
        seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    }
    let (_, crashed) = crash_run(&seat, &shared, crash_at, 3, Some(to)).await;
    assert!(crashed);
    assert_eq!(
        kind(&seat.database_path()).await.unwrap() == PathKind::Dir,
        expect_dir
    );
    // The older release opens `data/database` and writes to it.
    write_pairs(
        &open_per_seat(&seat.database_path()).await.unwrap(),
        &newer(6),
    )
    .await;

    seat.migrate(&shared, to).await.unwrap();
    assert_settled_on(&seat, &global, to, &newer(6)).await;
}

/// Forward: the marker says shared, the fence is not up yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_per_seat_store_written_after_a_forward_copy_wins() {
    // Step 5 is the marker flip to `shared`, step 6 the staged fence.
    for crash_at in [5, 6] {
        older_release_runs_after_crash(SeatStore::Shared, crash_at, true).await;
    }
}

/// Reverse: the copy was swapped in, the marker still says copying.
#[tokio::test(flavor = "multi_thread")]
async fn a_per_seat_store_written_after_a_reverse_swap_wins() {
    // Step 5 is the swap of the staged copy into `data/database`.
    older_release_runs_after_crash(SeatStore::PerSeat, 5, true).await;
}

/// A new seat under the shared runtime, never opened, run by an older
/// release (a rollback during setup): its per-seat store is the seat's.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_seat_an_older_release_ran_keeps_its_store() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(8));
    std::fs::create_dir_all(&seat.data).unwrap();
    let (global, shared) = open_shared(root.path()).await;
    assert_eq!(
        seat.store_for_launch(SeatStore::Shared).await.unwrap(),
        SeatStore::Shared
    );
    seed_per_seat(&seat, &seed(8)).await;
    // The open the shared runtime would make now refuses the directory.
    assert!(seat.open_shared(&shared).await.is_err());
    seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::Shared, &seed(8)).await;

    // The same with a marker a crash left between marker and fence.
    let other = SeatStorage::new(&process(root.path()), SeatNo(9));
    std::fs::create_dir_all(&other.data).unwrap();
    other.write_marker(SeatStoreMarker::Shared).await.unwrap();
    seed_per_seat(&other, &seed(9)).await;
    assert_eq!(other.settle(&shared).await.unwrap(), SeatStore::PerSeat);
    assert_eq!(per_seat_pairs(&other).await, seed(9));
    other.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_settled_on(&other, &global, SeatStore::Shared, &seed(9)).await;
}

/// A copy stuck partway is released by asking for the store that holds the
/// data: the partial destination is cleared, nothing is copied.
#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_copy_is_abandoned_for_the_store_that_holds_the_data() {
    use Step::*;
    for (to, back) in [
        (SeatStore::Shared, SeatStore::PerSeat),
        (SeatStore::PerSeat, SeatStore::Shared),
    ] {
        let root = tempfile::tempdir().unwrap();
        let seat = SeatStorage::new(&process(root.path()), SeatNo(2));
        seed_per_seat(&seat, &seed(2)).await;
        let (global, shared) = open_shared(root.path()).await;
        if to == SeatStore::PerSeat {
            seat.migrate(&shared, SeatStore::Shared).await.unwrap();
        }
        // Two batches of the copy, then the crash.
        let (_, crashed) = crash_run(&seat, &shared, 2, 3, Some(to)).await;
        assert!(crashed);
        let (steps, crashed) = crash_run(&seat, &shared, 100, 3, Some(back)).await;
        assert!(!crashed);
        assert_settled_on(&seat, &global, back, &seed(2)).await;
        // The marker, then only deletions: no copy toward either side.
        assert_eq!(steps[0], MarkerWritten);
        assert!(steps.len() <= 4, "{steps:?}");
    }
}

/// One seat that cannot move does not keep the others from moving or the
/// MG from starting; it is put back on its per-seat store.
#[tokio::test(flavor = "multi_thread")]
async fn prepare_seats_moves_the_others_past_a_seat_that_cannot_move() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let broken = SeatStorage::new(&process, SeatNo(0));
    let fine = SeatStorage::new(&process, SeatNo(1));
    seed_per_seat(&broken, &seed(0)).await;
    seed_per_seat(&fine, &seed(1)).await;
    // An unreadable per-seat store: the copy fails after its first marker.
    std::fs::write(broken.database_path().join("CURRENT"), "garbage\n").unwrap();

    prepare_seats(&process, &[SeatNo(0), SeatNo(1)], SeatStore::Shared)
        .await
        .unwrap();
    assert_eq!(broken.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(kind(&broken.database_path()).await.unwrap(), PathKind::Dir);
    assert_eq!(
        broken.store_for_launch(SeatStore::Shared).await.unwrap(),
        SeatStore::PerSeat
    );
    let (global, _shared) = open_shared(root.path()).await;
    assert_settled_on(&fine, &global, SeatStore::Shared, &seed(1)).await;
}

/// A forward move refuses up front, before any marker, when the shared
/// store's filesystem lacks room.
#[tokio::test(flavor = "multi_thread")]
async fn space_check_refuses_a_copy_that_does_not_fit() {
    let root = tempfile::tempdir().unwrap();
    ensure_space(root.path(), 1 << 20).await.unwrap();
    assert!(matches!(
        ensure_space(root.path(), u64::MAX / 4).await,
        Err(SeatStoreError::NoSpace { .. })
    ));
    check_renames(root.path()).await.unwrap();
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

/// A forward move deletes the per-seat store's checkpoints with it: they
/// hard-link its files and would keep their space in use.
#[tokio::test(flavor = "multi_thread")]
async fn forward_move_deletes_the_checkpoints() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(3));
    seed_per_seat(&seat, &seed(3)).await;
    let checkpoint = seat.data.join("db_checkpoints/41");
    std::fs::create_dir_all(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("000001.sst"), "x").unwrap();
    let (global, shared) = open_shared(root.path()).await;
    seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_settled_on(&seat, &global, SeatStore::Shared, &seed(3)).await;
    assert!(!seat.data.join("db_checkpoints").exists());
}

/// The first open of an unfenced seat refuses a partition that holds data:
/// only a copy may fill it, and a copy fences first.
#[tokio::test(flavor = "multi_thread")]
async fn first_open_refuses_a_partition_with_data() {
    let root = tempfile::tempdir().unwrap();
    let seat = SeatStorage::new(&process(root.path()), SeatNo(5));
    std::fs::create_dir_all(&seat.data).unwrap();
    let (_global, shared) = open_shared(root.path()).await;
    write_pairs(&shared.partition(seat.seat_no), &seed(5)).await;
    assert!(matches!(
        seat.open_shared(&shared).await,
        Err(SeatStoreError::Inconsistent(_))
    ));
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Absent);
}

/// A deletion of the shared store a crash interrupted leaves nothing at the
/// store's path; the next startup finishes it without opening anything.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_shared_store_deletion_is_finished() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let shared_path = shared_database_path(&process);
    let deleting = deleting_path(&process);
    std::fs::create_dir_all(&deleting).unwrap();
    std::fs::write(deleting.join("CURRENT"), "half deleted").unwrap();
    prepare_seats(&process, &[], SeatStore::PerSeat)
        .await
        .unwrap();
    assert!(!deleting.exists());
    assert!(!shared_path.exists());

    // A store no seat names is renamed away, then deleted.
    drop(open_shared(root.path()).await);
    prepare_seats(&process, &[], SeatStore::PerSeat)
        .await
        .unwrap();
    assert!(!shared_path.exists());
    assert!(!root.path().join("seats/shared").exists());
    assert!(!deleting.exists());
}

/// A move that failed after its source was replaced or before its fence
/// stood is put back on the per-seat store at `data/database`, which wins
/// over the marker, and the seat launches from it.
/// A first creation of the shared store interrupted before its database
/// leaves an empty `seats/shared`; a start that needs no shared store
/// deletes it, so that the downgrade check can pass.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_shared_directory_is_deleted_once_no_seat_needs_it() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let seat = SeatStorage::new(&process, SeatNo(0));
    let pairs = seed(0);
    seed_per_seat(&seat, &pairs).await;
    seat.write_marker(SeatStoreMarker::PerSeat).await.unwrap();
    std::fs::create_dir_all(root.path().join("seats/shared")).unwrap();
    assert!(!shared_database_path(&process).exists());

    let shared_in_use = prepare_seats(&process, &[SeatNo(0)], SeatStore::PerSeat)
        .await
        .unwrap();
    assert!(!shared_in_use);
    assert!(!root.path().join("seats/shared").exists());
    assert_eq!(per_seat_pairs(&seat).await, pairs);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_move_is_put_back_on_a_per_seat_store_that_wins() {
    // (a) Toward shared, failed after the `shared` flip (step 5), before
    // the fence's exchange; (b) toward per-seat, failed after the swap
    // (step 5), before the `per-seat` marker.
    for (to, crash_at, marker) in [
        (SeatStore::Shared, 5, SeatStoreMarker::Shared),
        (SeatStore::PerSeat, 5, SeatStoreMarker::CopyingToPerSeat),
    ] {
        let root = tempfile::tempdir().unwrap();
        let seat = SeatStorage::new(&process(root.path()), SeatNo(1));
        seed_per_seat(&seat, &seed(1)).await;
        let (global, shared) = open_shared(root.path()).await;
        if to == SeatStore::PerSeat {
            seat.migrate(&shared, SeatStore::Shared).await.unwrap();
        }
        let (_, crashed) = crash_run(&seat, &shared, crash_at, 3, Some(to)).await;
        assert!(crashed);
        assert_eq!(seat.marker().unwrap(), marker);
        assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Dir);

        put_back(&seat, &shared).await.unwrap();
        assert_settled_on(&seat, &global, SeatStore::PerSeat, &seed(1)).await;
        assert_eq!(
            seat.store_for_launch(SeatStore::Shared).await.unwrap(),
            SeatStore::PerSeat
        );
    }
}

/// Flush the RocksDB at `path` to a table file and corrupt its first data
/// block: the store still opens, but a scan fails on its first block read.
fn corrupt_first_block(path: &Path) {
    {
        let db = fedimint_rocksdb::rocksdb::DB::open_default(path).unwrap();
        db.flush().unwrap();
    }
    let table = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|file| file.extension() == Some("sst".as_ref()))
        .unwrap();
    let mut bytes = std::fs::read(&table).unwrap();
    bytes[16..64].fill(0xAB);
    std::fs::write(&table, bytes).unwrap();
}

/// A store that opens but fails a later block read (RocksDB's scan panics on
/// it) keeps its seat where its data is, and the other seat still moves.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_error_after_open_keeps_the_seat_and_moves_the_others() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let broken = SeatStorage::new(&process, SeatNo(0));
    let healthy = SeatStorage::new(&process, SeatNo(1));
    seed_per_seat(&broken, &seed(0)).await;
    seed_per_seat(&healthy, &seed(1)).await;
    corrupt_first_block(&broken.database_path());
    drop(open_per_seat(&broken.database_path()).await.unwrap());

    let shared_in_use = prepare_seats(&process, &[SeatNo(0), SeatNo(1)], SeatStore::Shared)
        .await
        .unwrap();

    assert!(shared_in_use);
    assert_eq!(broken.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(kind(&broken.database_path()).await.unwrap(), PathKind::Dir);
    assert_eq!(
        broken.store_for_launch(SeatStore::Shared).await.unwrap(),
        SeatStore::PerSeat
    );
    let (global, _shared) = open_shared(root.path()).await;
    assert_settled_on(&healthy, &global, SeatStore::Shared, &seed(1)).await;
}

/// A seat whose move back to its per-seat store fails stays in the shared
/// store, and under either per-seat runtime the daemon still runs it: in
/// the seats host, which opens the shared store.
#[tokio::test(flavor = "multi_thread")]
async fn a_seat_that_cannot_move_back_runs_from_the_shared_store_in_the_host() {
    let root = tempfile::tempdir().unwrap();
    let process = process(root.path());
    let stuck = SeatStorage::new(&process, SeatNo(0));
    let healthy = SeatStorage::new(&process, SeatNo(1));
    // Incompressible pairs fill seat 0's own blocks, so that seat 1's
    // partition starts in a later block than the corrupted first one.
    let mut stuck_pairs = seed(0);
    let mut state = 0x9E37_79B9_u32;
    for i in 0..4_u8 {
        let value = (0..8192)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                state.to_be_bytes()[0]
            })
            .collect();
        stuck_pairs.insert(vec![0x20, i], value);
    }
    seed_per_seat(&stuck, &stuck_pairs).await;
    seed_per_seat(&healthy, &seed(1)).await;
    let seats = [SeatNo(0), SeatNo(1)];
    prepare_seats(&process, &seats, SeatStore::Shared)
        .await
        .unwrap();
    // Seat 0's partition sorts first, so the first block holds its pairs.
    corrupt_first_block(&shared_database_path(&process));

    let shared_in_use = prepare_seats(&process, &seats, SeatStore::PerSeat)
        .await
        .unwrap();

    assert!(shared_in_use);
    assert_eq!(stuck.marker().unwrap(), SeatStoreMarker::Shared);
    assert_eq!(kind(&stuck.database_path()).await.unwrap(), PathKind::File);
    assert_eq!(healthy.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(per_seat_pairs(&healthy).await, seed(1));
    for runtime in [SeatRuntime::PerProcess, SeatRuntime::SingleProcess] {
        assert_eq!(
            SeatPlacement::new(runtime, shared_in_use),
            SeatPlacement {
                new_seats: SeatStore::PerSeat,
                hosted: true,
                open_shared: true,
            },
            "{runtime:?}"
        );
    }
    assert_eq!(
        stuck.store_for_launch(SeatStore::PerSeat).await.unwrap(),
        SeatStore::Shared
    );
    assert_eq!(
        healthy.store_for_launch(SeatStore::PerSeat).await.unwrap(),
        SeatStore::PerSeat
    );
    // With nothing left in the shared store, each runtime runs as it says.
    assert_eq!(
        SeatPlacement::new(SeatRuntime::PerProcess, false),
        SeatPlacement {
            new_seats: SeatStore::PerSeat,
            hosted: false,
            open_shared: false,
        }
    );
    assert_eq!(
        SeatPlacement::new(SeatRuntime::SingleProcessSharedDb, false),
        SeatPlacement {
            new_seats: SeatStore::Shared,
            hosted: true,
            open_shared: true,
        }
    );
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A reverse copy that fails partway, after its marker and first batch,
/// from a readable shared source, as a full disk would. If putting the seat
/// back succeeds, it runs from the shared store in the seats host under
/// either per-seat runtime. If that fails too, its launch refuses the
/// transitional marker instead of running from either store, and the next
/// startup without the failure moves it. The sibling moves back either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_reverse_copy_that_fails_midway_keeps_the_seat_on_its_shared_data() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    for put_back_fails in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let process = process(root.path());
        let stuck = SeatStorage::new(&process, SeatNo(0));
        let healthy = SeatStorage::new(&process, SeatNo(1));
        seed_per_seat(&stuck, &seed(0)).await;
        seed_per_seat(&healthy, &seed(1)).await;
        let seats = [SeatNo(0), SeatNo(1)];
        prepare_seats(&process, &seats, SeatStore::Shared)
            .await
            .unwrap();

        // The copy fails after the marker and the first batch. To make
        // putting the seat back fail too, the hook makes the seat directory,
        // which holds the marker, read-only, so no marker can be written.
        let armed = Arc::new(AtomicBool::new(true));
        let failing = armed.clone();
        let stuck_root = stuck.root.clone();
        let mut marker_written = false;
        inject_hook(&stuck, move |step| {
            if !failing.load(Ordering::SeqCst) {
                return Ok(());
            }
            match step {
                Step::MarkerWritten => {
                    marker_written = true;
                    Ok(())
                }
                Step::BatchWritten if marker_written => {
                    failing.store(false, Ordering::SeqCst);
                    if put_back_fails {
                        set_mode(&stuck_root, 0o555);
                    }
                    Err(SeatStoreError::Injected)
                }
                _ => Ok(()),
            }
        });

        let shared_in_use = prepare_seats(&process, &seats, SeatStore::PerSeat)
            .await
            .unwrap();

        assert!(shared_in_use, "put_back_fails: {put_back_fails}");
        assert_eq!(healthy.marker().unwrap(), SeatStoreMarker::PerSeat);
        assert_eq!(per_seat_pairs(&healthy).await, seed(1));
        assert_eq!(
            healthy.store_for_launch(SeatStore::PerSeat).await.unwrap(),
            SeatStore::PerSeat
        );
        assert_eq!(kind(&stuck.database_path()).await.unwrap(), PathKind::File);
        for runtime in [SeatRuntime::PerProcess, SeatRuntime::SingleProcess] {
            assert_eq!(
                SeatPlacement::new(runtime, shared_in_use),
                SeatPlacement {
                    new_seats: SeatStore::PerSeat,
                    hosted: true,
                    open_shared: true,
                },
                "{runtime:?}"
            );
        }
        {
            let (_global, shared) = open_shared(root.path()).await;
            assert_eq!(read_pairs(&shared.partition(SeatNo(0))).await, seed(0));
        }
        if put_back_fails {
            assert_eq!(stuck.marker().unwrap(), SeatStoreMarker::CopyingToPerSeat);
            assert!(matches!(
                stuck.store_for_launch(SeatStore::PerSeat).await,
                Err(SeatStoreError::Inconsistent(_))
            ));
        } else {
            assert_eq!(stuck.marker().unwrap(), SeatStoreMarker::Shared);
            assert_eq!(
                stuck.store_for_launch(SeatStore::PerSeat).await.unwrap(),
                SeatStore::Shared
            );
        }

        assert!(!armed.load(Ordering::SeqCst), "the copy failed once");
        set_mode(&stuck.root, 0o755);
        assert!(
            !prepare_seats(&process, &seats, SeatStore::PerSeat)
                .await
                .unwrap()
        );
        assert_eq!(stuck.marker().unwrap(), SeatStoreMarker::PerSeat);
        assert_eq!(per_seat_pairs(&stuck).await, seed(0));
        // The check the downgrade procedure gives operators.
        assert!(!root.path().join("seats/shared").exists());
    }
}
