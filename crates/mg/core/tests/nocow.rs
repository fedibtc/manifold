use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// The tests need btrfs, which CI does not have:
/// - `MG_TEST_BTRFS_DIR` names a directory on a single-device btrfs,
///   writable by a user that is not root (root ignores the unreadable
///   directory below);
/// - `MG_TEST_BTRFS_MULTI_DIR` one on a btrfs spanning two devices;
/// - `MG_TEST_BTRFS_NESTED_DIR` an empty directory on a single-device
///   btrfs with two mounts in it: `mirror` a btrfs spanning two devices,
///   and `bind` a bind mount of a directory on the first filesystem.
fn btrfs_dir(var: &str) -> Option<PathBuf> {
    let dir = std::env::var_os(var).map(PathBuf::from);
    if dir.is_none() {
        eprintln!("skipping: set {var} to a directory on btrfs");
    }
    dir
}

fn nocow(path: &Path) -> bool {
    let file = std::fs::File::open(path).unwrap();
    rustix::fs::ioctl_getflags(&file)
        .unwrap()
        .contains(IFlags::NOCOW)
}

#[test]
fn new_files_below_existing_seat_directories_are_written_in_place() {
    let Some(root) = btrfs_dir("MG_TEST_BTRFS_DIR") else {
        return;
    };
    let data_dir = tempfile::tempdir_in(root).unwrap();
    let data_dir = data_dir.path();
    // The seats directory is a symlink to where the seats are.
    let seats_target = data_dir.join("seats-volume");
    let seats = data_dir.join("seats");
    let database = seats_target.join("0/data/database");
    std::fs::create_dir_all(&database).unwrap();
    std::os::unix::fs::symlink(&seats_target, &seats).unwrap();
    std::fs::write(database.join("000001.log"), b"written before").unwrap();
    std::fs::create_dir_all(seats_target.join("2/data")).unwrap();
    // Unreadable: it fails, and the walk goes on with its sibling.
    let unreadable = seats_target.join("1");
    std::fs::create_dir_all(unreadable.join("data")).unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    // A symlink below the seats directory is not followed.
    let elsewhere = data_dir.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, seats_target.join("0/link")).unwrap();
    std::fs::write(data_dir.join("mg.db"), b"").unwrap();

    // seats, 0, 0/data, 0/data/database, 2 and 2/data; 1 fails.
    assert_eq!(
        set_seats_copy_on_write(&seats).unwrap(),
        Outcome {
            devices: 1,
            changed: 6,
            failed: 1,
            other_mounts: 0
        }
    );
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o755)).unwrap();
    for dir in ["", "0", "0/data", "0/data/database", "2", "2/data"] {
        assert!(
            nocow(&seats_target.join(dir)),
            "{dir:?} keeps copy-on-write"
        );
    }
    assert!(!nocow(&unreadable));
    assert!(!nocow(&elsewhere));
    assert!(
        !nocow(data_dir),
        "the data directory outside seats/ changed"
    );
    assert!(!nocow(&data_dir.join("mg.db")));
    // A file that already holds data keeps copy-on-write; the next one is
    // written in place, and so is a new seat's directory.
    assert!(!nocow(&database.join("000001.log")));
    std::fs::write(database.join("000002.log"), b"written after").unwrap();
    assert!(nocow(&database.join("000002.log")));
    std::fs::create_dir(seats.join("3")).unwrap();
    assert!(nocow(&seats.join("3")));
    // The next start changes only what the last one could not.
    assert_eq!(
        set_seats_copy_on_write(&seats).unwrap(),
        Outcome {
            devices: 1,
            changed: 2,
            failed: 0,
            other_mounts: 0
        }
    );
}

fn set_nocow(path: &Path) {
    let file = std::fs::File::open(path).unwrap();
    let flags = rustix::fs::ioctl_getflags(&file).unwrap();
    rustix::fs::ioctl_setflags(&file, flags | IFlags::NOCOW).unwrap();
}

/// A filesystem that gained a device since an earlier start: the
/// directories lose `No_COW`, so new files are checksummed again.
#[test]
fn a_filesystem_on_two_devices_gets_copy_on_write_back() {
    let Some(root) = btrfs_dir("MG_TEST_BTRFS_MULTI_DIR") else {
        return;
    };
    let seats = tempfile::tempdir_in(root).unwrap();
    let seats = seats.path();
    let database = seats.join("0/data/database");
    std::fs::create_dir_all(&database).unwrap();
    std::fs::create_dir(seats.join("1")).unwrap();
    for dir in [seats, &seats.join("0"), &seats.join("0/data"), &database] {
        set_nocow(dir);
    }
    std::fs::write(database.join("000001.log"), b"written without").unwrap();
    assert!(nocow(&database.join("000001.log")));

    assert_eq!(
        set_seats_copy_on_write(seats).unwrap(),
        Outcome {
            devices: 2,
            changed: 4,
            failed: 0,
            other_mounts: 0
        }
    );
    for dir in ["", "0", "0/data", "0/data/database", "1"] {
        assert!(!nocow(&seats.join(dir)), "{dir:?} keeps No_COW");
    }
    std::fs::write(database.join("000002.log"), b"written with").unwrap();
    assert!(!nocow(&database.join("000002.log")));
    // A file written without copy-on-write stays so until rewritten.
    assert!(nocow(&database.join("000001.log")));
}

/// A mount below `seats/`, such as a seat on its own mirrored filesystem
/// or a bind mount of an unrelated directory, is left alone.
#[test]
fn mounts_below_the_seats_directory_are_left_alone() {
    let Some(seats) = btrfs_dir("MG_TEST_BTRFS_NESTED_DIR") else {
        return;
    };
    let mirror = seats.join("mirror");
    let bind = seats.join("bind");
    std::fs::create_dir_all(mirror.join("data")).unwrap();
    std::fs::create_dir_all(bind.join("data")).unwrap();
    std::fs::create_dir_all(seats.join("0/data")).unwrap();

    assert_eq!(
        set_seats_copy_on_write(&seats).unwrap(),
        Outcome {
            devices: 1,
            changed: 3,
            failed: 0,
            other_mounts: 2
        }
    );
    assert!(nocow(&seats) && nocow(&seats.join("0")) && nocow(&seats.join("0/data")));
    for dir in [&mirror, &mirror.join("data"), &bind, &bind.join("data")] {
        assert!(!nocow(dir), "{} changed", dir.display());
    }
}
