use super::*;

/// The test needs a btrfs directory, which CI does not have: point
/// `MG_TEST_BTRFS_DIR` at one to run it.
#[test]
fn new_files_below_existing_directories_are_written_in_place() {
    let Some(root) = std::env::var_os("MG_TEST_BTRFS_DIR") else {
        eprintln!("skipping: set MG_TEST_BTRFS_DIR to a directory on btrfs");
        return;
    };
    let data_dir = tempfile::tempdir_in(root).expect("temp dir");
    let data_dir = data_dir.path();
    let database = data_dir.join("seats/0/data/database");
    std::fs::create_dir_all(&database).unwrap();
    std::fs::write(database.join("000001.log"), b"written before").unwrap();
    let elsewhere = tempfile::tempdir_in(data_dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), data_dir.join("link")).unwrap();

    let nocow = |path: &Path| {
        let file = std::fs::File::open(path).unwrap();
        rustix::fs::ioctl_getflags(&file)
            .unwrap()
            .contains(IFlags::NOCOW)
    };
    // data_dir, seats, seats/0, seats/0/data and the database directory.
    assert_eq!(disable_copy_on_write(data_dir).unwrap(), 5);
    for dir in [
        "",
        "seats",
        "seats/0",
        "seats/0/data",
        "seats/0/data/database",
    ] {
        assert!(nocow(&data_dir.join(dir)), "{dir:?} keeps copy-on-write");
    }
    // A file that already holds data keeps copy-on-write; the next one is
    // written in place.
    assert!(!nocow(&database.join("000001.log")));
    std::fs::write(database.join("000002.log"), b"written after").unwrap();
    assert!(nocow(&database.join("000002.log")));
    // The symlink's target is not this data directory's to change.
    assert!(!nocow(elsewhere.path()));
    // A second start changes nothing.
    assert_eq!(disable_copy_on_write(data_dir).unwrap(), 0);
}
