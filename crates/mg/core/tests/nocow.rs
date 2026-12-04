use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// The tests need btrfs, which CI does not have. `MG_TEST_BTRFS_DIR` names
/// a directory on a single-device btrfs, writable by a user that is not
/// root (root ignores the unreadable directory below);
/// `MG_TEST_BTRFS_MULTI_DIR` one on a btrfs spanning two devices.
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
        disable_copy_on_write(&seats).unwrap(),
        Outcome::Walked {
            changed: 6,
            failed: 1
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
        disable_copy_on_write(&seats).unwrap(),
        Outcome::Walked {
            changed: 2,
            failed: 0
        }
    );
}

#[test]
fn a_filesystem_on_two_devices_keeps_copy_on_write() {
    let Some(root) = btrfs_dir("MG_TEST_BTRFS_MULTI_DIR") else {
        return;
    };
    let seats = tempfile::tempdir_in(root).unwrap();
    std::fs::create_dir(seats.path().join("0")).unwrap();
    assert_eq!(
        disable_copy_on_write(seats.path()).unwrap(),
        Outcome::MultiDevice { devices: 2 }
    );
    assert!(!nocow(seats.path()));
    assert!(!nocow(&seats.path().join("0")));
}
