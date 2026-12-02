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
async fn crash_at_every_step(to: SeatStore, expected_steps: &[Step]) {
    let pairs = seed(3);
    let mut recovery_crashes = 0;
    for crash_at in 0..=expected_steps.len() {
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
            break;
        }
        assert_eq!(steps, expected_steps[..=crash_at]);
        assert_authoritative_holds(&seat, &shared, &pairs).await;

        // Crash again at every step of the recovery.
        for recovery_crash in 0.. {
            let (_, crashed) = crash_run(&seat, &shared, recovery_crash, 3, None).await;
            if !crashed {
                break;
            }
            recovery_crashes += 1;
            assert_authoritative_holds(&seat, &shared, &pairs).await;
        }
        // The first step writes the copying marker, so every crash resumes
        // the migration to its end.
        assert_settled_on(&seat, &global, to, &pairs).await;
        let (steps, _) = crash_run(&seat, &shared, 0, 3, None).await;
        assert_eq!(steps, [], "a settled seat takes no steps");
    }
    assert!(recovery_crashes > expected_steps.len());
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
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::Shared);

    // Before any open, it moves back without creating anything.
    seat.migrate(&shared, SeatStore::PerSeat).await.unwrap();
    assert_eq!(seat.marker().unwrap(), SeatStoreMarker::PerSeat);
    assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Absent);
    seat.migrate(&shared, SeatStore::Shared).await.unwrap();
    assert_eq!(kind(&seat.database_path()).await.unwrap(), PathKind::Absent);

    let pairs = seed(4);
    write_pairs(&seat.open_shared(&shared).await.unwrap(), &pairs).await;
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
    assert_eq!(fresh.marker().unwrap(), SeatStoreMarker::Shared);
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
    assert!(!shared_path.exists());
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
