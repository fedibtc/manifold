use super::*;

const GIB: u64 = 1024 * MIB;

#[test]
fn runtime_limit_counts_memory_the_seats_already_hold() {
    let budget = GIB;
    // 2.5 GiB available and nothing running: two seats fit.
    assert_eq!(memory_max_seats(5 * GIB / 2, 0, budget), 2);
    // The same host after two seats took 1 GiB privately: still two, not
    // two running plus two more.
    assert_eq!(memory_max_seats(3 * GIB / 2, GIB, budget), 2);
    // Running seats that outgrow the budget leave a limit below them.
    assert_eq!(memory_max_seats(GIB / 2, GIB / 4, budget), 0);
    assert_eq!(memory_max_seats(u64::MAX, u64::MAX, 1), u32::MAX);
}

/// Each whole week since the clock started adds the rate, on the week's
/// turn and not a second before; a clock set back counts no week.
#[test]
fn unlock_limit_adds_the_rate_for_each_whole_week_since_the_clock_started() {
    let earliest = SystemTime::UNIX_EPOCH + EARLIEST_UNLOCK_START;
    let started_at = earliest + Duration::from_secs(3_657_600);
    let clock = |base_seats| SeatUnlockClock {
        started_at,
        base_seats,
    };
    let unlock = SeatUnlock {
        start_seats: 3,
        per_week: 3,
    };
    let at = |secs: u64| started_at + Duration::from_secs(secs);
    let week = WEEK.as_secs();
    assert_eq!(clock(0).max_seats(unlock, at(0)), 3);
    assert_eq!(clock(0).max_seats(unlock, at(week - 1)), 3);
    assert_eq!(clock(0).max_seats(unlock, at(week)), 6);
    assert_eq!(clock(0).max_seats(unlock, at(3 * week - 1)), 9);
    assert_eq!(clock(0).max_seats(unlock, at(3 * week)), 12);
    assert_eq!(
        clock(0).max_seats(unlock, started_at - Duration::from_secs(week)),
        3
    );
    // An MG that upgraded with 5 seats keeps them, gets the start on top,
    // and grows from there.
    assert_eq!(clock(5).max_seats(unlock, at(0)), 8);
    assert_eq!(clock(5).max_seats(unlock, at(2 * week)), 14);
    // A week is 7 days of 86,400 seconds, not a calendar week.
    assert_eq!(week, 604_800);
}

/// A start recorded while the host's clock ran a year behind counts from
/// the release date, so correcting the clock does not credit 52 weeks.
#[test]
fn unlock_limit_counts_a_start_before_the_release_from_the_release() {
    let earliest = SystemTime::UNIX_EPOCH + EARLIEST_UNLOCK_START;
    let week = WEEK.as_secs();
    let clock = SeatUnlockClock {
        started_at: earliest - Duration::from_secs(365 * 24 * 60 * 60),
        base_seats: 2,
    };
    let unlock = SeatUnlock {
        start_seats: 3,
        per_week: 3,
    };
    let after = |secs: u64| earliest + Duration::from_secs(secs);
    assert_eq!(clock.max_seats(unlock, after(0)), 5);
    assert_eq!(clock.max_seats(unlock, after(week - 1)), 5);
    assert_eq!(clock.max_seats(unlock, after(week)), 8);
    // Still behind: no week counts.
    assert_eq!(
        clock.max_seats(unlock, earliest - Duration::from_secs(week)),
        5
    );
}

#[test]
fn cpu_limit_is_whole_budgets_of_the_measured_capacity() {
    let budget = |iterations| NonZeroU32::new(iterations);
    // Exactly k budgets give k seats; one iteration per second less gives
    // k - 1.
    assert_eq!(cpu_max_seats(3 * 40, budget(40)), Some(3));
    assert_eq!(cpu_max_seats(3 * 40 - 1, budget(40)), Some(2));
    assert_eq!(cpu_max_seats(3 * 40 + 39, budget(40)), Some(3));
    assert_eq!(cpu_max_seats(39, budget(40)), Some(0));
    assert_eq!(cpu_max_seats(27_123, budget(1)), Some(27_123));
    // No published budget is no CPU limit, not zero seats.
    assert_eq!(cpu_max_seats(0, None), None);
    assert_eq!(cpu_max_seats(u32::MAX, None), None);
}

#[test]
fn disk_limit_is_whole_per_seat_figures_of_the_filesystem_size() {
    let gb = |gb| NonZeroU32::new(gb).unwrap();
    // What ext4 reports as the size of a 1 TB and a 512 GB drive, after its
    // own overhead: 12 and 6 seats at the default 80 GB.
    assert_eq!(disk_max_seats(984_000_000_000, DEFAULT_SEAT_DISK), 12);
    assert_eq!(disk_max_seats(503_000_000_000, DEFAULT_SEAT_DISK), 6);
    // GB are 10^9 bytes: one byte short of k figures gives k - 1.
    assert_eq!(disk_max_seats(3 * 80 * GB, gb(80)), 3);
    assert_eq!(disk_max_seats(3 * 80 * GB - 1, gb(80)), 2);
    assert_eq!(disk_max_seats(80 * GB - 1, gb(80)), 0);
    assert_eq!(disk_max_seats(u64::MAX, gb(1)), u32::MAX);
}

#[test]
fn btrfs_takes_its_own_disk_figure_and_every_other_kind_the_general_one() {
    let gb = |gb| NonZeroU32::new(gb).unwrap();
    // What a 2 TB StartOS drive reports as its btrfs size.
    let filesystem = |kind| DataFilesystem {
        kind,
        bytes: 1_974_502_162_432,
    };
    assert_eq!(
        filesystem(FilesystemKind::BTRFS).max_seats(gb(80), gb(160)),
        12
    );
    for kind in [
        FilesystemKind::Known("ext4"),
        FilesystemKind::Known("zfs"),
        FilesystemKind::Other(0x1234_5678),
        FilesystemKind::Unknown,
    ] {
        assert_eq!(filesystem(kind).max_seats(gb(80), gb(160)), 24, "{kind}");
    }
}

#[test]
fn names_filesystems_by_statfs_magic() {
    assert_eq!(
        FilesystemKind::from_magic(0x9123_683E),
        FilesystemKind::BTRFS
    );
    assert_eq!(FilesystemKind::from_magic(0x2FC1_2FC1).to_string(), "zfs");
    assert_eq!(
        FilesystemKind::from_magic(0x1234_5678).to_string(),
        "0x12345678"
    );
    assert_ne!(
        FilesystemKind::of(&std::env::temp_dir()),
        FilesystemKind::Unknown
    );
    assert_eq!(
        FilesystemKind::of(Path::new("/nonexistent/mg-data")),
        FilesystemKind::Unknown
    );
}

#[test]
fn data_filesystem_size_is_the_whole_filesystem_not_its_free_space() {
    let dir = tempfile::TempDir::new().unwrap();
    let size = data_filesystem_bytes(dir.path()).unwrap();
    let stat = rustix::fs::statvfs(dir.path()).unwrap();
    let used = (stat.f_blocks - stat.f_bfree) * stat.f_frsize;
    let free = stat.f_bavail * stat.f_frsize;
    // Space in use and space reserved for root count toward the size too.
    assert!(size >= used + free, "size {size}, used {used}, free {free}");
    assert!(data_filesystem_bytes(&dir.path().join("missing")).is_err());
}

#[test]
fn smoothing_lowers_at_once_and_raises_after_three_agreeing_samples() {
    let mut smoothed = Smoothed::starting_at(6);
    assert_eq!(smoothed.push(4), 4);
    assert_eq!(smoothed.push(8), 4);
    assert_eq!(smoothed.push(8), 4);
    // The 4 has now left the window.
    assert_eq!(smoothed.push(8), 8);
    assert_eq!(smoothed.push(7), 7);
}

#[test]
fn a_restart_needs_three_samples_to_raise_the_stored_limit() {
    let mut smoothed = Smoothed::starting_at(1);
    assert_eq!(smoothed.push(12), 1);
    assert_eq!(smoothed.push(12), 1);
    assert_eq!(smoothed.push(12), 12);
    // A lower first sample still applies at once.
    assert_eq!(Smoothed::starting_at(5).push(2), 2);
}

#[test]
fn cgroup_limits_apply_from_the_own_group_and_every_ancestor() {
    let dirs = cgroup_dirs("0::/system.slice/mg.service\n");
    assert_eq!(
        dirs,
        [
            "/sys/fs/cgroup/system.slice/mg.service",
            "/sys/fs/cgroup/system.slice",
            "/sys/fs/cgroup",
        ]
        .map(std::path::PathBuf::from)
    );
    // A private cgroup namespace sees itself at the root.
    assert_eq!(
        cgroup_dirs("0::/\n"),
        [std::path::PathBuf::from("/sys/fs/cgroup")]
    );
    // Without a unified-hierarchy entry (cgroup v1 only), no limit applies.
    assert!(cgroup_dirs("4:memory:/docker/abc\n").is_empty());
}

#[test]
fn parses_mem_available() {
    let meminfo =
        "MemTotal:       16118776 kB\nMemFree:         391384 kB\nMemAvailable:    5527500 kB\n";
    assert_eq!(
        parse_mem_available_bytes(meminfo).unwrap(),
        5_527_500 * 1024
    );
    assert!(parse_mem_available_bytes("MemTotal: 1 kB\n").is_err());
}

#[test]
fn cgroup_headroom_applies_only_under_a_numeric_limit() {
    assert_eq!(
        cgroup_headroom_bytes(Some("4294967296\n"), Some("1073741824\n")),
        Some(3 * GIB)
    );
    assert_eq!(
        cgroup_headroom_bytes(Some("max\n"), Some("1073741824\n")),
        None
    );
    assert_eq!(cgroup_headroom_bytes(None, Some("1\n")), None);
    assert_eq!(cgroup_headroom_bytes(Some("1\n"), Some("5\n")), Some(0));
}
