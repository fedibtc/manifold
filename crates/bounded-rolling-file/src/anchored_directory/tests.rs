use super::*;

#[test]
fn wrong_type_fifo_is_rejected_without_blocking() {
    let temp = tempfile::tempdir().unwrap();
    let directory = AnchoredDirectory::open(temp.path()).unwrap();
    rustix::fs::mkfifoat(
        &directory.0,
        "incarnation",
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();

    assert!(
        directory
            .open_file(
                "incarnation",
                rustix::fs::OFlags::RDONLY,
                rustix::fs::Mode::empty()
            )
            .is_err()
    );
}

#[test]
fn creates_missing_directories_directly_below_the_root() {
    let root = tempfile::tempdir().unwrap();

    AnchoredDirectory::open_below(root.path(), Path::new("/first/second")).unwrap();

    assert!(root.path().join("first/second").is_dir());
}

#[test]
fn symlink_directly_below_the_root_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("target")).unwrap();
    std::os::unix::fs::symlink("target", root.path().join("link")).unwrap();

    assert!(AnchoredDirectory::open_below(root.path(), Path::new("/link")).is_err());
    assert!(AnchoredDirectory::open_below(root.path(), Path::new("/link/new")).is_err());
    assert!(!root.path().join("target/new").exists());
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn unreadable_root_is_searched_but_not_changed() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    std::fs::create_dir(root.path().join("existing")).unwrap();
    set_mode(0o300);
    // Permission bits do not restrict a privileged user.
    let restricted = File::open(root.path()).is_err();
    let existing = AnchoredDirectory::open_below(root.path(), Path::new("/existing/journal"));
    let missing = AnchoredDirectory::open_below(root.path(), Path::new("/missing/journal"));
    set_mode(0o700);

    existing.unwrap();
    if restricted {
        assert!(missing.is_err());
        assert!(!root.path().join("missing").exists());
    }
}
