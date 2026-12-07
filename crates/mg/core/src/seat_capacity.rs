//! How many seats this host's memory, CPU and disk carry, and how many it
//! has unlocked so far (`crates/mg/specs/REQ-seat-capacity-default.md`).
//!
//! One task writes the runtime inputs beside the operator's limits: a limit
//! from sampled memory, one from the measured CPU capacity
//! ([`crate::cpu_capacity`]), one from the data filesystem's size, one from
//! the seats unlocked since the unlock clock started, and the
//! publication's seat limit and per-seat
//! monthly data, which the operator's data budget is divided by
//! ([`crate::db::SeatLimits::data_max_seats`]). Admission uses the lowest
//! limit, and the database applies each write without breaking the
//! offer-epoch invariant ([`crate::db::Db::update_seats_config`]).

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use fedi_decentralized_domain::{
    AdmittedFeaturePolicy, DEFAULT_MAX_SEATS_PER_MG, DEFAULT_SEAT_DISK_GB,
    DEFAULT_SEAT_DISK_GB_BTRFS, DEFAULT_SEAT_MEMORY_BUDGET_MIB, DEFAULT_SEAT_MONTHLY_DATA_GB,
    SeatUnlock,
};
use tokio::sync::watch;

use crate::cpu_capacity::CpuCapacity;
use crate::db::SeatsConfigUpdate;
use crate::fleet::Fleet;

#[cfg(test)]
#[path = "../tests/seat_capacity.rs"]
mod tests;

const MIB: u64 = 1024 * 1024;
/// The publication's default data per seat, for when there is no publication.
const DEFAULT_SEAT_MONTHLY_DATA: std::num::NonZeroU32 =
    std::num::NonZeroU32::new(DEFAULT_SEAT_MONTHLY_DATA_GB).expect("the default is nonzero");
/// The publication's default disk per seat, for when there is no publication.
const DEFAULT_SEAT_DISK: NonZeroU32 =
    NonZeroU32::new(DEFAULT_SEAT_DISK_GB).expect("the default is nonzero");
/// The publication's default disk per seat on btrfs, for when there is no
/// publication.
const DEFAULT_SEAT_DISK_BTRFS: NonZeroU32 =
    NonZeroU32::new(DEFAULT_SEAT_DISK_GB_BTRFS).expect("the default is nonzero");
/// Disk figures are in GB of 10^9 bytes, as drives are sold.
const GB: u64 = 1_000_000_000;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A raised limit takes effect only once this many consecutive samples agree,
/// while a lowered one takes effect at once.
const RAISE_AFTER_SAMPLES: usize = 3;

const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// When this MG started unlocking seats, and how many it ran then
/// ([`crate::db::Db::seat_unlock_clock`]). The first start of the release
/// that brings the unlock limit starts it, and a restore starts it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeatUnlockClock {
    pub(crate) started_at: SystemTime,
    pub(crate) base_seats: u32,
}

impl SeatUnlockClock {
    /// The runtime limit from the seats unlocked by `now`. A clock set back
    /// before the start counts no week, and so does a start before
    /// `credible_from`, which no correct clock recorded: its weeks count only
    /// once it starts again at a credible time.
    pub(crate) fn max_seats(
        self,
        unlock: SeatUnlock,
        now: SystemTime,
        credible_from: SystemTime,
    ) -> u32 {
        if self.started_at < credible_from {
            return unlock.max_seats(self.base_seats, 0);
        }
        let elapsed = now.duration_since(self.started_at).unwrap_or_default();
        let whole_weeks = elapsed.as_secs() / WEEK.as_secs();
        unlock.max_seats(self.base_seats, whole_weeks)
    }
}

/// The runtime limit on total seats: one seat per whole budget of the memory
/// the seats can use, which is what is available plus what this daemon's
/// seat processes already hold privately.
fn memory_max_seats(available_ram_bytes: u64, seat_process_bytes: u64, budget_bytes: u64) -> u32 {
    let seats = available_ram_bytes.saturating_add(seat_process_bytes) / budget_bytes;
    u32::try_from(seats).unwrap_or(u32::MAX)
}

/// The runtime limit from CPU: one seat per whole per-seat budget of the
/// measured capacity, or none while the publication sets no budget.
fn cpu_max_seats(iterations_per_sec: u32, budget: Option<NonZeroU32>) -> Option<u32> {
    budget.map(|budget| iterations_per_sec / budget)
}

/// The runtime limit from disk: one seat per whole per-seat figure of the data
/// filesystem's size. Size stands in for the drive's write endurance, which
/// grows with it and which the MG cannot read.
fn disk_max_seats(filesystem_bytes: u64, seat_disk_gb: NonZeroU32) -> u32 {
    let seats = filesystem_bytes / (u64::from(seat_disk_gb.get()) * GB);
    u32::try_from(seats).unwrap_or(u32::MAX)
}

/// The filesystem that holds the MG data directory, as the disk seat limit
/// sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataFilesystem {
    pub kind: FilesystemKind,
    /// From [`data_filesystem_bytes`].
    pub bytes: u64,
}

impl DataFilesystem {
    /// The disk seat limit: one seat per whole per-seat figure of the size,
    /// the btrfs figure on btrfs and the general one on every other kind.
    fn max_seats(self, seat_disk_gb: NonZeroU32, seat_disk_gb_btrfs: NonZeroU32) -> u32 {
        let figure = if self.kind == FilesystemKind::BTRFS {
            seat_disk_gb_btrfs
        } else {
            seat_disk_gb
        };
        disk_max_seats(self.bytes, figure)
    }
}

/// The kind of filesystem that holds the MG data directory, where the seats'
/// databases sync every consensus unit. Filesystems count and write those
/// small synced writes differently: btrfs writes several times more per sync
/// than ext4 or ZFS, so it gets its own disk figure, and storage figures in
/// telemetry compare only within one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesystemKind {
    Known(&'static str),
    /// A filesystem not in [`FILESYSTEM_MAGICS`], by its `statfs` magic.
    Other(u32),
    /// `statfs` failed.
    Unknown,
}

const BTRFS_MAGIC: u32 = 0x9123_683E;

/// `statfs` `f_type` magics, from Linux `include/uapi/linux/magic.h` and
/// OpenZFS.
const FILESYSTEM_MAGICS: &[(u32, &str)] = &[
    (0xEF53, "ext4"),
    (BTRFS_MAGIC, "btrfs"),
    (0x5846_5342, "xfs"),
    (0x2FC1_2FC1, "zfs"),
    (0xF2F5_2010, "f2fs"),
    (0xCA45_1A4E, "bcachefs"),
    (0x794C_7630, "overlayfs"),
    (0x0102_1994, "tmpfs"),
    (0x6573_5546, "fuse"),
    (0x6969, "nfs"),
];

impl FilesystemKind {
    pub const BTRFS: Self = Self::Known("btrfs");

    /// The filesystem that holds `path`.
    pub fn of(path: &Path) -> Self {
        match rustix::fs::statfs(path) {
            // `f_type` is a signed word on some targets; the magics are 32-bit.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Ok(stat) => Self::from_magic(stat.f_type as u32),
            Err(_) => Self::Unknown,
        }
    }

    fn from_magic(magic: u32) -> Self {
        FILESYSTEM_MAGICS
            .iter()
            .find(|(known, _)| *known == magic)
            .map_or(Self::Other(magic), |(_, name)| Self::Known(name))
    }
}

impl std::fmt::Display for FilesystemKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Known(name) => formatter.write_str(name),
            Self::Other(magic) => write!(formatter, "0x{magic:x}"),
            Self::Unknown => formatter.write_str("unknown"),
        }
    }
}

/// The size of the filesystem that holds `path`, used or not: its blocks
/// times their size, which is what `df` reports as its size. Free space does
/// not enter, since the limit is about how much writing the drive takes.
pub fn data_filesystem_bytes(path: &Path) -> anyhow::Result<u64> {
    let stat = rustix::fs::statvfs(path)
        .context("statvfs the data directory to derive a seat capacity")?;
    Ok(stat.f_blocks.saturating_mul(stat.f_frsize))
}

/// Lower at once; raise only after [`RAISE_AFTER_SAMPLES`] samples.
struct Smoothed(VecDeque<u32>);

impl Smoothed {
    /// Start from the stored limit, so a restart also needs
    /// [`RAISE_AFTER_SAMPLES`] samples to raise it.
    fn starting_at(stored: u32) -> Self {
        Self(VecDeque::from([stored]))
    }

    fn push(&mut self, sample: u32) -> u32 {
        if self.0.len() == RAISE_AFTER_SAMPLES {
            self.0.pop_front();
        }
        self.0.push_back(sample);
        *self.0.iter().min().expect("a sample was just pushed")
    }
}

/// Write the runtime seat limits once, then keep writing them until the
/// runtime shuts down: on every newly admitted publication, and every
/// [`SAMPLE_INTERVAL`], which also moves the unlock limit within that interval
/// of a week's turn. The first write completes before this returns, so a
/// caller that awaits it before serving seat RPCs admits no quote under limits
/// the retained publication does not allow. On a host without procfs the
/// memory limit keeps its stored value (4 seats until a first sample). The CPU
/// limit divides `cpu`, measured once at start; without a measurement (local
/// E2E) there is no CPU limit. The disk limit divides `data_filesystem`, also
/// measured once at start, and is likewise absent without it.
///
/// Fails when the unlock clock cannot be read or the first write does not
/// commit: serving seats then could sell under limits the publication does
/// not allow. Later writes that fail log and keep the stored limits.
pub async fn start_runtime_seat_limits(
    fleet: Arc<Fleet>,
    policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
    cpu: Option<CpuCapacity>,
    data_filesystem: Option<DataFilesystem>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    start_with_credible_time(fleet, policy, cpu, data_filesystem, credible_time()).await
}

/// [`start_runtime_seat_limits`] with the earliest wall-clock time the unlock
/// clock trusts.
pub(crate) async fn start_with_credible_time(
    fleet: Arc<Fleet>,
    mut policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
    cpu: Option<CpuCapacity>,
    data_filesystem: Option<DataFilesystem>,
    credible_from: SystemTime,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let mut limits = RuntimeLimits {
        smoothed: Smoothed::starting_at(
            fleet.availability_snapshot().await.limits.memory_max_seats,
        ),
        sample_memory: true,
        // The limits start after onboarding, a restore included, so only the
        // credible-time restart below changes the clock while they run.
        unlock_clock: fleet
            .db()
            .seat_unlock_clock()
            .await
            .context("read the seat unlock clock")?,
        credible_from,
        fleet,
        cpu,
        data_filesystem,
    };
    limits
        .write(&mut policy)
        .await
        .context("write the runtime seat limits before serving seats")?;
    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = policy.changed() => {
                    if changed.is_err() {
                        // The publication runtime ended; keep sampling memory.
                        tokio::time::sleep(SAMPLE_INTERVAL).await;
                    }
                }
                () = tokio::time::sleep(SAMPLE_INTERVAL) => {}
            }
            if let Err(error) = limits.write(&mut policy).await {
                tracing::warn!(%error, "failed to record the runtime seat limits");
            }
        }
    }))
}

/// The wall-clock time before which this host's clock cannot be right: this
/// release's build date, 2026-12-04 UTC. A host without a real-time clock can
/// start near 1970 until NTP sets it.
fn credible_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_342_400)
}

struct RuntimeLimits {
    fleet: Arc<Fleet>,
    cpu: Option<CpuCapacity>,
    data_filesystem: Option<DataFilesystem>,
    smoothed: Smoothed,
    sample_memory: bool,
    unlock_clock: SeatUnlockClock,
    credible_from: SystemTime,
}

impl RuntimeLimits {
    async fn write(
        &mut self,
        policy: &mut watch::Receiver<Option<AdmittedFeaturePolicy>>,
    ) -> anyhow::Result<()> {
        let (
            policy_max_seats,
            budget_mib,
            cpu_budget,
            seat_monthly_data_gb,
            seat_disk_gb,
            seat_disk_gb_btrfs,
            seat_unlock,
        ) = policy.borrow_and_update().as_ref().map_or(
            (
                DEFAULT_MAX_SEATS_PER_MG,
                DEFAULT_SEAT_MEMORY_BUDGET_MIB,
                None,
                DEFAULT_SEAT_MONTHLY_DATA,
                DEFAULT_SEAT_DISK,
                DEFAULT_SEAT_DISK_BTRFS,
                SeatUnlock::default(),
            ),
            |policy| {
                (
                    policy.max_seats_per_mg(),
                    policy.seat_memory_budget_mib(),
                    policy.seat_cpu_iterations_per_sec(),
                    policy.seat_monthly_data_gb(),
                    policy.seat_disk_gb(),
                    policy.seat_disk_gb_btrfs(),
                    policy.seat_unlock(),
                )
            },
        );
        let now = SystemTime::now();
        self.restart_unlock_clock_at_credible_time(now).await;
        let unlock_max_seats = Some(self.unlock_clock.max_seats(
            seat_unlock,
            now,
            self.credible_from,
        ));
        let mut memory_limit = None;
        if self.sample_memory {
            match detect_available_ram_bytes() {
                Ok(available) => {
                    memory_limit = Some(self.smoothed.push(memory_max_seats(
                        available,
                        seat_process_bytes(),
                        u64::from(budget_mib) * MIB,
                    )));
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot sample memory; the memory seat limit stays");
                    self.sample_memory = false;
                }
            }
        }
        let update = SeatsConfigUpdate {
            memory_max_seats: memory_limit,
            policy_max_seats: Some(policy_max_seats),
            cpu_max_seats: Some(
                self.cpu
                    .as_ref()
                    .and_then(|cpu| cpu_max_seats(cpu.iterations_per_sec, cpu_budget)),
            ),
            disk_max_seats: Some(
                self.data_filesystem
                    .map(|filesystem| filesystem.max_seats(seat_disk_gb, seat_disk_gb_btrfs)),
            ),
            unlock_max_seats,
            policy_seat_monthly_data_gb: Some(seat_monthly_data_gb),
            ..SeatsConfigUpdate::default()
        };
        self.fleet.update_seats_config(update).await?;
        Ok(())
    }

    /// A clock that started before [`Self::credible_from`] started while the
    /// host's clock was wrong. Once the host's clock is credible, start it
    /// again now with the same seats, so correcting the clock credits no
    /// week the host never ran.
    /// Until that write commits, [`SeatUnlockClock::max_seats`] counts no
    /// week from the old start.
    async fn restart_unlock_clock_at_credible_time(&mut self, now: SystemTime) {
        let clock = self.unlock_clock;
        if clock.started_at >= self.credible_from || now < self.credible_from {
            return;
        }
        match self.fleet.db().restart_seat_unlock_clock(now).await {
            Ok(()) => {
                self.unlock_clock = SeatUnlockClock {
                    started_at: now,
                    ..clock
                };
            }
            Err(error) => {
                tracing::warn!(%error, "cannot restart the seat unlock clock; it counts no week yet");
            }
        }
    }
}

/// Available (not total) RAM: other services share the host, and the limit
/// must not budget memory they already hold. A container's cgroup limit
/// bounds it further, since `/proc/meminfo` reports the whole host.
pub(crate) fn detect_available_ram_bytes() -> anyhow::Result<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .context("read /proc/meminfo to derive a seat capacity")?;
    let available = parse_mem_available_bytes(&meminfo)?;
    let cgroups = std::fs::read_to_string("/proc/self/cgroup")
        .map(|cgroup| cgroup_dirs(&cgroup))
        .unwrap_or_default();
    let cgroup = cgroups
        .iter()
        .filter_map(|dir| {
            let read = |file| std::fs::read_to_string(dir.join(file)).ok();
            cgroup_headroom_bytes(
                read("memory.max").as_deref(),
                read("memory.current").as_deref(),
            )
        })
        .min();
    Ok(cgroup.map_or(available, |cgroup| cgroup.min(available)))
}

fn parse_mem_available_bytes(meminfo: &str) -> anyhow::Result<u64> {
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .context("/proc/meminfo has no MemAvailable line")?;
    let kib: u64 = line
        .split_whitespace()
        .nth(1)
        .context("MemAvailable line has no value")?
        .parse()
        .context("MemAvailable value is not a number")?;
    Ok(kib * 1024)
}

/// The cgroup v2 directories that bound this process: its own and each
/// ancestor up to the root of the unified hierarchy. A limit on any of them
/// applies, for example on the slice of a systemd service.
fn cgroup_dirs(proc_self_cgroup: &str) -> Vec<std::path::PathBuf> {
    let root = std::path::Path::new("/sys/fs/cgroup");
    let Some(own) = proc_self_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
    else {
        return Vec::new();
    };
    root.join(own.trim().trim_start_matches('/'))
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .map(std::path::Path::to_path_buf)
        .collect()
}

/// Remaining room under a cgroup v2 memory limit, or `None` without one.
fn cgroup_headroom_bytes(max: Option<&str>, current: Option<&str>) -> Option<u64> {
    let max: u64 = max?.trim().parse().ok()?;
    let current: u64 = current?.trim().parse().ok()?;
    Some(max.saturating_sub(current))
}

/// Private memory held by this daemon's direct children, the seat
/// `fedimintd` processes. Zero where it cannot be read.
fn seat_process_bytes() -> u64 {
    let parent = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("status")).ok())
        .filter(|status| status_field(status, "PPid") == Some(parent.as_str()))
        .filter_map(|status| {
            let kib = status_field(&status, "RssAnon")?.strip_suffix(" kB")?;
            kib.trim().parse::<u64>().ok()?.checked_mul(1024)
        })
        .sum()
}

fn status_field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map(str::trim)
}
