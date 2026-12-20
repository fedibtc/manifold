//! The daemon's latest verdict on whether a new seat would be served.
//!
//! The daemon probes its prerequisites ([`ReadinessProbe`]) and [`run`] hands
//! each report to [`crate::fleet::Fleet::set_seat_readiness`], which gates
//! admission on it.
//! Only fixed codes and this MG's own uptime figures cross this boundary: the
//! report is shown to the operator, and the same values are shared as
//! telemetry.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fedi_decentralized_domain::{
    AdmittedFeaturePolicy, MaxPressurePercent, MgVersion, MinUptimePercent,
};
use fedi_decentralized_nostr::mg::{AdvertisedUptime, Permille, PermilleOutOfRange};
use fedi_decentralized_service_manifold_guardian::{SEAT_READINESS_EVENT, SeatId};
use tokio::sync::watch;

use crate::fleet::Fleet;
use crate::host_pressure::{HostPressure, PressureSample, PressureState, PressureTotals};
use crate::ordering_latency::{self, MAX_ORDERING_LATENCY_MS, OrderingTotals, SeatBaselines};

/// One uptime slot: the daemon records one per readiness run, and runs at
/// least once per slot while it is up.
pub const UPTIME_SLOT_SECS: u64 = 10 * 60;

const DAY_SECS: f64 = 24.0 * 60.0 * 60.0;

/// One readiness check's outcome; never a remote value or error text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessOutcome {
    Pass,
    /// The check does not apply to this deployment.
    NotApplicable,
    RelayDisconnected,
    DiscoveryRecordMissing,
    BitcoinUnavailable,
    BitcoinWrongNetwork,
    BitcoinSyncing,
    BitcoinNoFeeRate,
    /// This MG's release is older than the setup-payment policy's minimum.
    MgVersionTooOld,
    /// The 6-hour CPU, IO or memory pressure average is over the
    /// setup-payment policy maximum.
    #[serde(rename = "host_pressure_6h_high")]
    SixHourPressureHigh,
    /// The 3.5-day CPU, IO or memory pressure average is over the
    /// setup-payment policy maximum.
    #[serde(rename = "host_pressure_3_5d_high")]
    HalfWeekPressureHigh,
    /// This host's cgroup pressure counters cannot be read.
    HostPressureUnavailable,
    /// No pressure interval has been measured yet: a fresh install measures
    /// one before it sells.
    HostPressureMeasuring,
    /// The 6-hour average time this MG's seats take to order their own
    /// consensus items is over the 5-second maximum.
    OrderingLatencyHigh,
    /// The one-day uptime score is under the setup-payment policy minimum.
    #[serde(rename = "uptime_1d_low")]
    DayUptimeLow,
    /// The seven-day uptime score is under the setup-payment policy minimum.
    #[serde(rename = "uptime_7d_low")]
    WeekUptimeLow,
    /// The thirty-day uptime score is under the setup-payment policy minimum.
    #[serde(rename = "uptime_30d_low")]
    MonthUptimeLow,
    /// This MG's uptime history is shorter than the setup-payment policy
    /// requires before it sells new seats, while its scores so far pass. A
    /// wait, not a fault: it raises no attention.
    UptimeHistoryShort,
}

impl ReadinessOutcome {
    pub fn passed(self) -> bool {
        matches!(self, Self::Pass | Self::NotApplicable)
    }

    /// Whether the operator should look at this outcome: every failure but
    /// the wait for a long enough uptime history, which ends by itself.
    pub fn needs_attention(self) -> bool {
        !self.passed() && self != Self::UptimeHistoryShort
    }

    /// The serialized code, for tracing fields.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::NotApplicable => "not_applicable",
            Self::RelayDisconnected => "relay_disconnected",
            Self::DiscoveryRecordMissing => "discovery_record_missing",
            Self::BitcoinUnavailable => "bitcoin_unavailable",
            Self::BitcoinWrongNetwork => "bitcoin_wrong_network",
            Self::BitcoinSyncing => "bitcoin_syncing",
            Self::BitcoinNoFeeRate => "bitcoin_no_fee_rate",
            Self::MgVersionTooOld => "mg_version_too_old",
            Self::SixHourPressureHigh => "host_pressure_6h_high",
            Self::HalfWeekPressureHigh => "host_pressure_3_5d_high",
            Self::HostPressureUnavailable => "host_pressure_unavailable",
            Self::HostPressureMeasuring => "host_pressure_measuring",
            Self::OrderingLatencyHigh => "ordering_latency_high",
            Self::DayUptimeLow => "uptime_1d_low",
            Self::WeekUptimeLow => "uptime_7d_low",
            Self::MonthUptimeLow => "uptime_30d_low",
            Self::UptimeHistoryShort => "uptime_history_short",
        }
    }
}

/// One completed readiness run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
pub struct ReadinessReport {
    /// Unix time the run completed.
    #[ts(type = "number")]
    pub checked_at_ms: u64,
    pub relay: ReadinessOutcome,
    pub discovery: ReadinessOutcome,
    pub bitcoin: ReadinessOutcome,
    /// This MG's release against the setup-payment policy's minimum.
    pub version: ReadinessOutcome,
    /// The MG's CPU, IO and memory pressure against the setup-payment
    /// policy's maximums.
    pub pressure: ReadinessOutcome,
    /// The pressure averages this run compared; `None` where the counters
    /// cannot be read or no interval has been measured yet.
    pub host_pressure: Option<HostPressure>,
    /// The maximum pressures this run compared against, from the
    /// setup-payment policy or its defaults; `None` where the check does not
    /// apply, and in a probe's report before the run compares.
    pub max_host_pressure: Option<HostPressure>,
    /// How fast this MG's running seats order their own consensus items,
    /// against a fixed 5-second maximum.
    pub ordering_latency: ReadinessOutcome,
    /// The 6-hour average ordering latency this run compared, in
    /// milliseconds; `None` where the check does not apply or no interval
    /// has been measured yet.
    pub ordering_latency_6h_ms: Option<u32>,
    /// The maximum this run compared against, in milliseconds; `None` where
    /// the check does not apply, and in a probe's report before the run
    /// compares.
    pub max_ordering_latency_6h_ms: Option<u32>,
    pub uptime: ReadinessOutcome,
    /// The uptime scores this run compared and the minimums it compared them
    /// against; `None` before the run records its slot, when recording it
    /// failed, or while a required uptime history has no slot yet.
    pub uptime_comparison: Option<UptimeComparison>,
    /// How much longer this MG's uptime history must run before it may sell
    /// new seats, in seconds; zero when it is long enough or the policy
    /// requires none.
    #[ts(type = "number")]
    pub uptime_history_wait_secs: u64,
}

/// One figure per uptime window, in per-mille: the 0.1% the gate compares at.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
pub struct UptimePermille {
    #[serde(rename = "1d")]
    pub day: u16,
    #[serde(rename = "7d")]
    pub week: u16,
    #[serde(rename = "30d")]
    pub month: u16,
}

impl TryFrom<UptimePermille> for AdvertisedUptime {
    type Error = PermilleOutOfRange;

    fn try_from(scores: UptimePermille) -> Result<Self, Self::Error> {
        Ok(Self {
            day: Permille::try_from(scores.day)?,
            week: Permille::try_from(scores.week)?,
            month: Permille::try_from(scores.month)?,
        })
    }
}

impl From<MinUptimePercent> for UptimePermille {
    fn from(min: MinUptimePercent) -> Self {
        Self {
            day: u16::from(min.day) * 10,
            week: u16::from(min.week) * 10,
            month: u16::from(min.month) * 10,
        }
    }
}

impl UptimePermille {
    /// The readiness outcome of these scores against `min`, naming the
    /// shortest window that fails.
    pub fn outcome(self, min: Self) -> ReadinessOutcome {
        [
            (self.day, min.day, ReadinessOutcome::DayUptimeLow),
            (self.week, min.week, ReadinessOutcome::WeekUptimeLow),
            (self.month, min.month, ReadinessOutcome::MonthUptimeLow),
        ]
        .into_iter()
        .find(|(score, min, _)| score < min)
        .map_or(ReadinessOutcome::Pass, |(_, _, low)| low)
    }
}

/// The uptime scores one readiness run compared, beside the setup-payment
/// policy minimums it compared them against.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
pub struct UptimeComparison {
    pub scores: UptimePermille,
    pub minimums: UptimePermille,
    /// Per window, how long this MG must stay up without a break before the
    /// score reaches its minimum; zero for a window that passes.
    pub wait_secs: UptimeWaitSecs,
}

/// One wait per uptime window, in seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, ts_rs::TS)]
pub struct UptimeWaitSecs {
    #[serde(rename = "1d")]
    #[ts(type = "number")]
    pub day: u64,
    #[serde(rename = "7d")]
    #[ts(type = "number")]
    pub week: u64,
    #[serde(rename = "30d")]
    #[ts(type = "number")]
    pub month: u64,
}

impl ReadinessReport {
    pub fn ready(&self) -> bool {
        self.prerequisites_passed()
            && self.version.passed()
            && self.pressure.passed()
            && self.ordering_latency.passed()
            && self.uptime.passed()
    }

    /// Whether the only thing keeping this MG from new seats is the wait for
    /// a long enough uptime history. Retrying sooner than the next slot
    /// cannot end it.
    pub fn only_waiting_for_uptime_history(&self) -> bool {
        self.uptime == ReadinessOutcome::UptimeHistoryShort
            && Self {
                uptime: ReadinessOutcome::Pass,
                ..*self
            }
            .ready()
    }

    /// Whether the probed prerequisites passed. These decide whether a
    /// slot counts as up, so the uptime gate cannot keep itself closed. The
    /// version, pressure and ordering latency checks are not among them: an
    /// MG below the policy's minimum release, too busy for more seats, or
    /// slow to order its seats' items still serves its seats, so it is up.
    pub fn prerequisites_passed(&self) -> bool {
        self.relay.passed() && self.discovery.passed() && self.bitcoin.passed()
    }
}

/// The version check: `current` against the policy's minimum release, as
/// SemVer. Without a minimum the check does not apply.
pub fn version_outcome(current: &MgVersion, minimum: Option<&MgVersion>) -> ReadinessOutcome {
    match minimum {
        None => ReadinessOutcome::NotApplicable,
        Some(minimum) if current.is_older_than(minimum) => ReadinessOutcome::MgVersionTooOld,
        Some(_) => ReadinessOutcome::Pass,
    }
}

/// This daemon's own release.
pub fn this_mg_version() -> MgVersion {
    env!("CARGO_PKG_VERSION")
        .parse()
        .expect("the workspace version is SemVer")
}

/// The pressure check for one run, from recording this run's reading (the
/// pressure history after it), whether this run read the counters, and the
/// maximums it compares against. Returns the outcome and the averages to
/// report. Counters that cannot be read or a history that cannot be stored,
/// or no interval measured yet, fail the check rather than pass it.
pub fn pressure_outcome(
    recorded: anyhow::Result<Option<PressureState>>,
    read: bool,
    max: HostPressure,
) -> (ReadinessOutcome, Option<HostPressure>) {
    let Ok(state) = recorded else {
        return (ReadinessOutcome::HostPressureUnavailable, None);
    };
    let pressure = state
        .filter(|_| read)
        .and_then(|state| state.averages)
        .map(HostPressure::from);
    let outcome = match pressure {
        _ if !read => ReadinessOutcome::HostPressureUnavailable,
        None => ReadinessOutcome::HostPressureMeasuring,
        Some(pressure) => pressure.outcome(max),
    };
    (outcome, pressure)
}

/// How much of the recent past this MG was up: exponential moving averages
/// over [`UPTIME_SLOT_SECS`] slots with 1-, 7- and 30-day time constants,
/// each between 0 and 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UptimeScores {
    pub day: f64,
    pub week: f64,
    pub month: f64,
}

impl UptimeScores {
    /// The scores history starts at, with its first up slot: a new MG has
    /// less margin than one with a good record.
    pub const START: Self = Self {
        day: 0.95,
        week: 0.95,
        month: 0.95,
    };

    /// The scores of no slot at all, which measured averages start from.
    pub const ZERO: Self = Self {
        day: 0.0,
        week: 0.0,
        month: 0.0,
    };

    /// The readiness outcome of these scores against the policy minimums,
    /// naming the shortest window that fails. Scores compare at the 0.1%
    /// telemetry reports: up slots approach 1 without reaching it, so an
    /// exact comparison would never pass a minimum of 100.
    pub fn outcome(self, min: MinUptimePercent) -> ReadinessOutcome {
        self.permille().outcome(min.into())
    }

    /// These scores rounded to the 0.1% the gate compares at, so what the
    /// operator sees is exactly what the gate decided on, beside the minimums
    /// and the up time each window needs to reach its minimum.
    pub fn comparison(self, min: MinUptimePercent) -> UptimeComparison {
        UptimeComparison {
            scores: self.permille(),
            minimums: min.into(),
            wait_secs: UptimeWaitSecs {
                day: wait_secs(self.day, min.day, WINDOW_DAYS[0]),
                week: wait_secs(self.week, min.week, WINDOW_DAYS[1]),
                month: wait_secs(self.month, min.month, WINDOW_DAYS[2]),
            },
        }
    }

    pub fn permille(self) -> UptimePermille {
        // A score is a weighted average of 0s and 1s, so it stays in 0..=1.
        let permille = |score: f64| (score.clamp(0.0, 1.0) * 1000.0).round() as u16;
        UptimePermille {
            day: permille(self.day),
            week: permille(self.week),
            month: permille(self.month),
        }
    }

    /// Each score through `f`, with its window's time constant in days.
    fn map(self, f: impl Fn(f64, f64) -> f64) -> Self {
        Self {
            day: f(self.day, WINDOW_DAYS[0]),
            week: f(self.week, WINDOW_DAYS[1]),
            month: f(self.month, WINDOW_DAYS[2]),
        }
    }
}

/// Time constants of the day, week and month scores, in days.
const WINDOW_DAYS: [f64; 3] = [1.0, 7.0, 30.0];

/// The share of a score that is left after `slots` more slots: each slot
/// multiplies it by `exp(-slot / tau)`.
fn keep(slots: u64, days: f64) -> f64 {
    (-(slots as f64) * UPTIME_SLOT_SECS as f64 / (days * DAY_SECS)).exp()
}

/// How long a score must see only up slots before the gate passes it at
/// `min_percent`, rounded up to whole slots. Each up slot multiplies the
/// shortfall `1 - score` by `keep`, and the gate passes a score that rounds to
/// the minimum at 0.1%, which is half a step under it.
fn wait_secs(score: f64, min_percent: u8, days: f64) -> u64 {
    let target = (f64::from(min_percent) * 10.0 - 0.5) / 1000.0;
    if score >= target {
        return 0;
    }
    let slots = ((1.0 - target) / (1.0 - score)).ln() / keep(1, days).ln();
    slots.ceil() as u64 * UPTIME_SLOT_SECS
}

/// The durable uptime history: the scores after the last recorded slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Uptime {
    /// The moving averages: from [`UptimeScores::START`] at the first up
    /// slot, until a required history replaces that head start with what
    /// the MG measured.
    pub scores: UptimeScores,
    /// The last recorded slot, in Unix time divided by [`UPTIME_SLOT_SECS`].
    pub slot: u64,
    pub history: UptimeHistory,
}

/// What this MG measured without the head start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UptimeHistory {
    /// An earlier release kept only the scores. Measuring starts at this
    /// release's first recorded slot; the MG identity was created at
    /// `identity_created_secs`, in Unix time.
    UpgradePending {
        identity_created_secs: u64,
    },
    Measuring(MeasuredUptime),
}

/// Where measuring began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UptimeOrigin {
    /// At this MG's first up slot.
    FirstUpSlot,
    /// At the upgrade from a release that kept only the scores, when this
    /// MG had existed for `age_secs`.
    Upgrade { age_secs: u64 },
}

/// What an MG recorded since it started measuring, without a head start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeasuredUptime {
    pub origin: UptimeOrigin,
    /// The slot measuring starts after.
    pub since: u64,
    /// How many slots since then were up.
    pub up_slots: u64,
    /// The moving averages of those slots from 0, before bias correction.
    pub recent: UptimeScores,
    /// The longest required history, in days, whose completion replaced
    /// the scores with these figures; 0 while they still carry the head
    /// start.
    pub proven_days: u32,
}

impl MeasuredUptime {
    fn start(origin: UptimeOrigin, since: u64) -> Self {
        Self {
            origin,
            since,
            up_slots: 0,
            recent: UptimeScores::ZERO,
            proven_days: 0,
        }
    }

    /// Whether the scores already hold a record of `required_secs`: an
    /// upgraded MG that was that old at the upgrade, or a history whose
    /// completion at that length or longer replaced them.
    fn proven(&self, required_secs: u64) -> bool {
        let at_upgrade =
            matches!(self.origin, UptimeOrigin::Upgrade { age_secs } if age_secs >= required_secs);
        at_upgrade || u64::from(self.proven_days) * DAY_SECS as u64 >= required_secs
    }

    /// The real figures after `slot`, `None` before the first measured slot.
    pub fn scores(&self, slot: u64) -> Option<UptimeScores> {
        let slots = slot.saturating_sub(self.since);
        (slots > 0).then(|| {
            self.recent
                .map(|recent, days| self.window(slots, 0, recent, days))
        })
    }

    /// One window's real figure after `slots` measured slots and `ups` more
    /// up ones: the window's recent average, bias-corrected so its slots
    /// carry `1 - exp(-slots / tau)` of weight and an outage at the end counts
    /// as fully as it would for an MG with a long record. While the history
    /// is no longer than the window, the share of its slots that were up
    /// where that is lower, so an early outage counts in full too. A longer
    /// history is judged on the average alone: the share covers all of it,
    /// and would hold an outage from long before the window against it.
    fn window(&self, slots: u64, ups: u64, recent: f64, days: f64) -> f64 {
        let recent = recent * keep(ups, days) + (1.0 - keep(ups, days));
        // Capped, as rounding can carry an all-up average past 1.
        let average = (recent / (1.0 - keep(slots + ups, days))).min(1.0);
        if ((slots + ups) * UPTIME_SLOT_SECS) as f64 > days * DAY_SECS {
            return average;
        }
        let share = (self.up_slots + ups) as f64 / (slots + ups) as f64;
        share.min(average)
    }

    /// The scores against `min` after `slot`, with the up time each window
    /// needs to pass, while the history is shorter than `required_slots`:
    /// the real figures until the history is long enough, and from the slot
    /// that completes it the moving averages carrying on from them.
    fn comparison(
        &self,
        slot: u64,
        required_slots: u64,
        min: MinUptimePercent,
    ) -> Option<UptimeComparison> {
        let scores = self.scores(slot)?;
        let slots = slot - self.since;
        let remaining = required_slots.saturating_sub(slots);
        let wait = |recent: f64, min_percent: u8, days: f64| {
            let target = (f64::from(min_percent) * 10.0 - 0.5) / 1000.0;
            for ups in 0..remaining {
                if self.window(slots, ups, recent, days) >= target {
                    return ups * UPTIME_SLOT_SECS;
                }
            }
            let proven = self.window(slots, remaining, recent, days);
            remaining * UPTIME_SLOT_SECS + wait_secs(proven, min_percent, days)
        };
        Some(UptimeComparison {
            scores: scores.permille(),
            minimums: min.into(),
            wait_secs: UptimeWaitSecs {
                day: wait(self.recent.day, min.day, WINDOW_DAYS[0]),
                week: wait(self.recent.week, min.week, WINDOW_DAYS[1]),
                month: wait(self.recent.month, min.month, WINDOW_DAYS[2]),
            },
        })
    }
}

impl Uptime {
    /// Account for `slot`, which counts as up when `up`, under a required
    /// history of `min_history_days`. Every slot since the last recorded one
    /// counts as down: no daemon ran to record it. A slot at or before the
    /// last recorded one changes nothing. History starts at the first up
    /// slot, so setup before the MG first passes its prerequisites costs it
    /// nothing.
    ///
    /// Once the measured history is as long as required, its real figures
    /// replace the scores, and the moving averages carry on from them: the
    /// head start is gone for good. A longer requirement later replaces them
    /// again once the history is that long.
    pub fn record(
        previous: Option<Self>,
        slot: u64,
        up: bool,
        min_history_days: u32,
    ) -> Option<Self> {
        let previous = match previous {
            Some(previous) => previous,
            None if up => Self {
                scores: UptimeScores::START,
                slot: slot.saturating_sub(1),
                history: UptimeHistory::Measuring(MeasuredUptime::start(
                    UptimeOrigin::FirstUpSlot,
                    slot.saturating_sub(1),
                )),
            },
            None => return None,
        };
        if slot <= previous.slot {
            return Some(previous);
        }
        let fold = |scores: UptimeScores, gap: u64| {
            scores.map(|score, days| {
                score * keep(gap, days) + if up { 1.0 - keep(1, days) } else { 0.0 }
            })
        };
        let mut measured = match previous.history {
            // The slots before the upgrade are the scores' alone, so the time
            // an MG was stopped for it neither counts towards its wait nor
            // makes it younger.
            UptimeHistory::UpgradePending {
                identity_created_secs,
            } => MeasuredUptime::start(
                UptimeOrigin::Upgrade {
                    age_secs: (slot * UPTIME_SLOT_SECS).saturating_sub(identity_created_secs),
                },
                slot - 1,
            ),
            UptimeHistory::Measuring(measured) => measured,
        };
        measured.up_slots += u64::from(up);
        measured.recent = fold(measured.recent, slot - previous.slot.max(measured.since));
        let mut scores = fold(previous.scores, slot - previous.slot);
        let required_secs = u64::from(min_history_days) * DAY_SECS as u64;
        if required_secs > 0
            && !measured.proven(required_secs)
            && (slot - measured.since) * UPTIME_SLOT_SECS >= required_secs
        {
            scores = measured
                .scores(slot)
                .expect("a measured slot was just recorded");
            measured.proven_days = min_history_days;
        }
        Some(Self {
            scores,
            slot,
            history: UptimeHistory::Measuring(measured),
        })
    }
}

/// What one run's uptime check compares, under the setup-payment policy's
/// required uptime history.
///
/// Without a requirement, the scores. With one, an MG is judged on what it
/// measured, with no head start, until the history is long enough; then the
/// scores carry on from those figures ([`Uptime::record`]). An MG that was
/// already as old as the requirement when it upgraded keeps its scores,
/// which hold its record from before.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UptimeGate {
    /// `None` while a required history has no measured slot yet.
    pub scores: Option<UptimeScores>,
    /// How much longer the history must run, in seconds.
    pub history_wait_secs: u64,
    /// While waiting: the history after its last slot and the slots it
    /// needs, so the up time each window needs follows the history.
    waiting: Option<(MeasuredUptime, u64, u64)>,
}

impl UptimeGate {
    /// The gate for `history`, `None` before the first up slot, when the
    /// policy requires `min_history_days` of it.
    pub fn new(history: Option<Uptime>, min_history_days: u32) -> Self {
        let required_secs = u64::from(min_history_days) * DAY_SECS as u64;
        let judged = |scores| Self {
            scores: Some(scores),
            history_wait_secs: 0,
            waiting: None,
        };
        let to_come = Self {
            scores: None,
            history_wait_secs: required_secs,
            waiting: None,
        };
        if required_secs == 0 {
            return judged(history.map_or(UptimeScores::START, |history| history.scores));
        }
        let Some(history) = history else {
            return to_come;
        };
        let measured = match history.history {
            // Measuring starts at the first record of this release, but an
            // identity already as old as the requirement at the last recorded
            // slot keeps its scores, as it will at that first record.
            UptimeHistory::UpgradePending {
                identity_created_secs,
            } => {
                let age_secs =
                    (history.slot * UPTIME_SLOT_SECS).saturating_sub(identity_created_secs);
                if age_secs >= required_secs {
                    return judged(history.scores);
                }
                return to_come;
            }
            UptimeHistory::Measuring(measured) => measured,
        };
        if measured.proven(required_secs) {
            return judged(history.scores);
        }
        let measured_secs = history.slot.saturating_sub(measured.since) * UPTIME_SLOT_SECS;
        let Some(scores) = measured.scores(history.slot) else {
            return to_come;
        };
        if measured_secs >= required_secs {
            // Long enough, though not recorded under this requirement yet:
            // the figures its next slot carries on from.
            return judged(scores);
        }
        Self {
            scores: Some(scores),
            history_wait_secs: required_secs - measured_secs,
            waiting: Some((measured, history.slot, required_secs / UPTIME_SLOT_SECS)),
        }
    }

    /// The gate when a run could not record its slot: zeros, with a required
    /// history all still to come, so it stays closed even under minimums of
    /// 0.
    pub fn unrecorded(min_history_days: u32) -> Self {
        Self {
            scores: Some(UptimeScores::ZERO),
            ..Self::new(None, min_history_days)
        }
    }

    /// The readiness outcome against the policy minimums: a failing window
    /// first, so a real outage during the wait is reported as one, then the
    /// wait.
    pub fn outcome(self, min: MinUptimePercent) -> ReadinessOutcome {
        // Without scores the history has no slot yet, so it is still short.
        let low = self
            .scores
            .map_or(ReadinessOutcome::Pass, |scores| scores.outcome(min));
        if low == ReadinessOutcome::Pass && self.history_wait_secs > 0 {
            ReadinessOutcome::UptimeHistoryShort
        } else {
            low
        }
    }

    pub fn comparison(self, min: MinUptimePercent) -> Option<UptimeComparison> {
        match self.waiting {
            Some((measured, slot, required_slots)) => {
                measured.comparison(slot, required_slots, min)
            }
            None => self.scores.map(|scores| scores.comparison(min)),
        }
    }
}

/// This MG's own prerequisites for a new seat: relay, discovery and Bitcoin.
/// The daemon probes them against its endpoint and backend; the run sets the
/// version and uptime outcomes.
#[async_trait::async_trait]
pub trait ReadinessProbe: Send {
    async fn probe(&mut self) -> ReadinessReport;
}

/// The ordering latency counters of this MG's running seats, read from each
/// seat's loopback metrics port.
#[async_trait::async_trait]
pub trait OrderingLatencySource: Send {
    /// One entry per running seat: its cumulative ordering latency counters,
    /// or `None` when its metrics cannot be read. Empty without running
    /// seats.
    async fn read(&mut self) -> Vec<(SeatId, Option<OrderingTotals>)>;
}

const NOT_READY_INTERVAL: Duration = Duration::from_secs(60);

/// Run until aborted: probe, record this uptime slot, apply the verdict to
/// `fleet`, journal it, and wait for the next slot while ready or waiting
/// only for a longer uptime history, or a minute while failing, or until the
/// setup-payment policy changes. `clock` is the
/// wall clock slots are counted in, and `read_pressure` reads the cgroup's
/// pressure counters ([`host_pressure::read_cgroup_pressure`]); a deployment
/// without it, such as a local end-to-end test whose MGs share one busy
/// host's cgroup, does not apply the pressure check. `ordering_latency` reads
/// the running seats' ordering latency; without it, as in the same local
/// end-to-end test, the ordering latency check does not apply.
pub async fn run(
    mut probe: impl ReadinessProbe,
    fleet: Arc<Fleet>,
    mut feature_policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
    clock: impl Fn() -> SystemTime + Send,
    read_pressure: Option<impl Fn() -> anyhow::Result<PressureTotals> + Send>,
    mut ordering_latency: Option<impl OrderingLatencySource>,
) {
    let this_release = this_mg_version();
    let mut warned_pressure = false;
    let mut seat_baselines = SeatBaselines::default();
    loop {
        let mut report = probe.probe().await;
        let (min, min_history_days, version, max_pressure) = {
            let policy = feature_policy.borrow_and_update();
            let policy = policy.as_ref();
            (
                policy.map_or_else(MinUptimePercent::default, |policy| {
                    policy.min_uptime_percent()
                }),
                policy.map_or(0, |policy| policy.min_uptime_history_days()),
                version_outcome(
                    &this_release,
                    policy.and_then(|policy| policy.min_mg_version()),
                ),
                HostPressure::from(policy.map_or_else(MaxPressurePercent::default, |policy| {
                    policy.max_pressure_percent()
                })),
            )
        };
        // Recording this slot also accounts for every slot since the last
        // record, such as a restart's downtime.
        let recorded_at = clock();
        let recorded = match fleet
            .record_uptime_slot(recorded_at, report.prerequisites_passed(), min_history_days)
            .await
        {
            Ok(history) => Some(history),
            Err(error) => {
                tracing::warn!(%error, "failed to record an uptime slot");
                None
            }
        };
        let reading = read_pressure.as_ref().map(|read| match read() {
            Ok(totals) => {
                warned_pressure = false;
                Some(PressureSample {
                    at: recorded_at,
                    totals,
                })
            }
            Err(error) => {
                if !warned_pressure {
                    warned_pressure = true;
                    tracing::warn!(%error, "cannot read the cgroup pressure counters");
                }
                None
            }
        });
        report.version = version;
        if let Some(reading) = reading {
            let recorded = fleet
                .record_host_pressure(reading)
                .await
                .inspect_err(|error| {
                    tracing::warn!(%error, "failed to record the pressure reading");
                });
            let (pressure, host_pressure) =
                pressure_outcome(recorded, reading.is_some(), max_pressure);
            report.pressure = pressure;
            report.host_pressure = host_pressure;
            report.max_host_pressure = Some(max_pressure);
        } else {
            report.pressure = ReadinessOutcome::NotApplicable;
        }
        if let Some(source) = ordering_latency.as_mut() {
            let readings = source.read().await;
            let median = seat_baselines.interval_median(&readings);
            let recorded = if readings.is_empty() {
                None
            } else {
                Some(
                    fleet
                        .record_ordering_latency(recorded_at, median)
                        .await
                        .inspect_err(|error| {
                            tracing::warn!(%error, "failed to record the ordering latency");
                        }),
                )
            };
            let applies = recorded.is_some();
            let (outcome, average) = ordering_latency::outcome(recorded);
            report.ordering_latency = outcome;
            report.ordering_latency_6h_ms = average;
            report.max_ordering_latency_6h_ms = applies.then_some(MAX_ORDERING_LATENCY_MS);
        } else {
            report.ordering_latency = ReadinessOutcome::NotApplicable;
        }
        let gate = recorded.map(|history| UptimeGate::new(history, min_history_days));
        // The operator sees no figures for a slot that was not recorded,
        // rather than zeros it cannot trust.
        let judged = gate.unwrap_or(UptimeGate::unrecorded(min_history_days));
        report.uptime = judged.outcome(min);
        report.uptime_comparison = gate.and_then(|gate| gate.comparison(min));
        report.uptime_history_wait_secs = judged.history_wait_secs;
        let scores = judged.scores;
        let ready = report.ready();
        journal_readiness(&report, scores, min);
        if let Err(error) = fleet.set_seat_readiness(report).await {
            tracing::warn!(%error, "failed to apply the seat readiness verdict");
        }
        // Retrying a failure sooner helps only when a retry can pass: a short
        // uptime history grows one slot at a time.
        let wait = if ready || report.only_waiting_for_uptime_history() {
            until_slot_after(recorded_at, clock())
        } else {
            NOT_READY_INTERVAL
        };
        wait_for_next_run(wait, &mut feature_policy).await;
    }
}

/// Wait `wait`, or less if the setup-payment policy changes first, since a
/// new policy can change the verdict (its minimum release or uptime). A
/// policy that can no longer change only leaves the timer.
async fn wait_for_next_run(
    wait: Duration,
    policy: &mut watch::Receiver<Option<AdmittedFeaturePolicy>>,
) {
    tokio::select! {
        () = tokio::time::sleep(wait) => {}
        Ok(()) = policy.changed() => {}
    }
}

/// The time from now to just past the start of the slot after the one
/// `recorded_at` falls in, so a ready MG runs once in every slot and misses
/// none, even when recording crossed a boundary.
fn until_slot_after(recorded_at: SystemTime, now: SystemTime) -> Duration {
    let recorded = recorded_at
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_secs();
    let next =
        UNIX_EPOCH + Duration::from_secs((recorded / UPTIME_SLOT_SECS + 1) * UPTIME_SLOT_SECS + 1);
    // A clock set back while recording must not stretch the wait past one
    // slot, which would leave the last verdict standing unchecked.
    next.duration_since(now)
        .unwrap_or(Duration::ZERO)
        .min(Duration::from_secs(UPTIME_SLOT_SECS + 1))
}

/// Journal one completed run for telemetry, with each score to the 0.1% the
/// gate compares at.
fn journal_readiness(
    report: &ReadinessReport,
    scores: Option<UptimeScores>,
    min: MinUptimePercent,
) {
    let pct = |score: f64| (score * 1000.0).round() / 10.0;
    let pct_of = |permille: u16| f64::from(permille) / 10.0;
    let pressure = report.host_pressure;
    let max = report.max_host_pressure;
    tracing::info!(
        safe_to_share = true,
        ready = report.ready(),
        relay = report.relay.as_str(),
        discovery = report.discovery.as_str(),
        bitcoin = report.bitcoin.as_str(),
        version = report.version.as_str(),
        pressure = report.pressure.as_str(),
        cpu_pressure_6h_pct = pressure.map(|pressure| pct_of(pressure.cpu.six_hours)),
        cpu_pressure_3_5d_pct = pressure.map(|pressure| pct_of(pressure.cpu.three_and_a_half_days)),
        io_pressure_6h_pct = pressure.map(|pressure| pct_of(pressure.io.six_hours)),
        io_pressure_3_5d_pct = pressure.map(|pressure| pct_of(pressure.io.three_and_a_half_days)),
        max_cpu_pressure_6h_pct = max.map(|max| pct_of(max.cpu.six_hours)),
        max_cpu_pressure_3_5d_pct = max.map(|max| pct_of(max.cpu.three_and_a_half_days)),
        max_io_pressure_6h_pct = max.map(|max| pct_of(max.io.six_hours)),
        max_io_pressure_3_5d_pct = max.map(|max| pct_of(max.io.three_and_a_half_days)),
        memory_pressure_6h_pct = pressure.map(|pressure| pct_of(pressure.memory.six_hours)),
        memory_pressure_3_5d_pct =
            pressure.map(|pressure| pct_of(pressure.memory.three_and_a_half_days)),
        max_memory_pressure_6h_pct = max.map(|max| pct_of(max.memory.six_hours)),
        max_memory_pressure_3_5d_pct = max.map(|max| pct_of(max.memory.three_and_a_half_days)),
        ordering_latency = report.ordering_latency.as_str(),
        ordering_latency_6h_ms = report.ordering_latency_6h_ms,
        max_ordering_latency_6h_ms = report.max_ordering_latency_6h_ms,
        uptime = report.uptime.as_str(),
        uptime_1d_pct = scores.map(|scores| pct(scores.day)),
        uptime_7d_pct = scores.map(|scores| pct(scores.week)),
        uptime_30d_pct = scores.map(|scores| pct(scores.month)),
        min_uptime_1d_pct = min.day,
        min_uptime_7d_pct = min.week,
        min_uptime_30d_pct = min.month,
        "{SEAT_READINESS_EVENT}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_pressure::{self, PressurePermille};

    const HOUR: u64 = 6;
    const DAY: u64 = 24 * HOUR;

    /// Only the named window checked, at `percent`.
    fn only(day: u8, week: u8, month: u8) -> MinUptimePercent {
        MinUptimePercent { day, week, month }
    }

    fn up_for(mut uptime: Uptime, slots: u64) -> Uptime {
        for _ in 0..slots {
            uptime = Uptime::record(Some(uptime), uptime.slot + 1, true, 0).unwrap();
        }
        uptime
    }

    /// A history that has been up for good.
    fn fully_up(slot: u64) -> Uptime {
        with_scores(
            UptimeScores {
                day: 1.0,
                week: 1.0,
                month: 1.0,
            },
            slot,
        )
    }

    /// A history at `scores` after `slot`, measuring from there.
    fn with_scores(scores: UptimeScores, slot: u64) -> Uptime {
        Uptime {
            scores,
            slot,
            history: UptimeHistory::Measuring(MeasuredUptime::start(
                UptimeOrigin::FirstUpSlot,
                slot,
            )),
        }
    }

    /// Slots, from `outage` after a good record and a matching gap, until
    /// `min` passes again.
    fn closed_after(outage: u64, min: MinUptimePercent) -> u64 {
        let mut uptime = Uptime::record(Some(fully_up(1000)), 1000 + outage + 1, true, 0).unwrap();
        let mut slots = 0;
        while uptime.scores.outcome(min) != ReadinessOutcome::Pass {
            uptime = up_for(uptime, 1);
            slots += 1;
        }
        slots
    }

    /// History starts at 95% with the slot before the first up one, so a new
    /// MG has less margin than one with a good record.
    #[test]
    fn history_starts_at_95_percent_at_the_first_up_slot() {
        assert_eq!(Uptime::record(None, 1000, false, 0), None);
        let first = Uptime::record(None, 1000, true, 0).unwrap();
        assert_eq!(first.slot, 1000);
        let keep = (-1.0f64 / (7.0 * DAY as f64)).exp();
        assert!(
            (first.scores.week - (0.95 * keep + 1.0 - keep)).abs() < 1e-12,
            "{first:?}"
        );
        assert!(first.scores.day > first.scores.week);
        assert!(first.scores.week > first.scores.month);
    }

    /// One day missing from a 7-day average leaves e^(-1/7) of it plus the
    /// up slot after it, under the bar. Up slots shrink the 13.2% shortfall
    /// to the 10.05% that reports as 90.0% in 7 ln(13.2 / 10.05) = 1.92 days.
    #[test]
    fn a_day_offline_closes_the_week_window_for_about_two_days() {
        let after_gap = Uptime::record(Some(fully_up(1000)), 1000 + DAY, true, 0).unwrap();
        let keep = (-1.0f64 / (7.0 * DAY as f64)).exp();
        assert!(
            (after_gap.scores.week - ((-1.0f64 / 7.0).exp() + 1.0 - keep)).abs() < 1e-12,
            "{after_gap:?}"
        );
        assert_eq!(
            after_gap.scores.outcome(only(0, 90, 0)),
            ReadinessOutcome::WeekUptimeLow
        );
        let days = closed_after(DAY - 1, only(0, 90, 0)) as f64 / DAY as f64;
        assert!((days - 1.92).abs() < 0.01, "{days} days");
    }

    /// Under the 70% one-day minimum, up to about 24 ln(1 / 0.7) = 8.6 hours
    /// down passes, and 12 hours down closes it for 24 ln(0.393 / 0.3) = 6.5
    /// hours.
    #[test]
    fn the_day_window_holds_an_mg_closed_for_hours_after_a_long_outage() {
        assert_eq!(closed_after(8 * HOUR, only(70, 0, 0)), 0);
        assert_ne!(closed_after(9 * HOUR, only(70, 0, 0)), 0);
        let hours = closed_after(12 * HOUR, only(70, 0, 0)) as f64 / HOUR as f64;
        assert!((hours - 6.5).abs() < 0.25, "{hours} hours");
    }

    /// An MG down 2 hours every day settles near 91.7% up: over the 90%
    /// seven-day minimum, under the 93% thirty-day one.
    #[test]
    fn the_month_window_closes_an_mg_that_is_often_down_a_little() {
        let mut uptime = fully_up(0);
        for day in 0..120 {
            uptime = Uptime::record(Some(uptime), day * DAY + 2 * HOUR, true, 0).unwrap();
            uptime = up_for(uptime, DAY - 2 * HOUR - 1);
        }
        let scores = uptime.scores;
        assert!((scores.month - 22.0 / 24.0).abs() < 0.01, "{scores:?}");
        assert_eq!(
            scores.outcome(MinUptimePercent::default()),
            ReadinessOutcome::MonthUptimeLow
        );
        assert_eq!(scores.outcome(only(70, 90, 0)), ReadinessOutcome::Pass);
    }

    #[test]
    fn the_outcome_names_the_shortest_failing_window() {
        let scores = UptimeScores {
            day: 0.5,
            week: 0.5,
            month: 0.5,
        };
        assert_eq!(
            scores.outcome(MinUptimePercent::default()),
            ReadinessOutcome::DayUptimeLow
        );
        assert_eq!(
            scores.outcome(only(0, 90, 93)),
            ReadinessOutcome::WeekUptimeLow
        );
        assert_eq!(scores.outcome(only(0, 0, 0)), ReadinessOutcome::Pass);
    }

    #[test]
    fn down_slots_lower_it_and_up_slots_do_not() {
        let start = fully_up(1000);
        assert_eq!(up_for(start, 500).scores, start.scores);
        let down = Uptime::record(Some(start), 1001, false, 0).unwrap();
        assert!(down.scores.day < 1.0 && down.scores.week < 1.0 && down.scores.month < 1.0);
        // A slot missed while the daemon was down weighs the same as one
        // recorded down.
        let missed = Uptime::record(Some(start), 1002, true, 0).unwrap();
        let recorded = Uptime::record(Some(down), 1002, true, 0).unwrap();
        assert!((missed.scores.month - recorded.scores.month).abs() < 1e-12);
        assert!((missed.scores.day - recorded.scores.day).abs() < 1e-12);
    }

    #[test]
    fn a_minimum_of_100_passes_after_recovery() {
        let down = Uptime::record(Some(fully_up(1000)), 1001 + HOUR, true, 0).unwrap();
        assert_eq!(
            down.scores.outcome(only(0, 100, 0)),
            ReadinessOutcome::WeekUptimeLow
        );
        // An hour down leaves 99.41%; 99.95% rounds to 100.0% after
        // about 7 ln(0.0059 / 0.0005) = 17.3 days.
        let recovered = up_for(down, 18 * DAY);
        assert!(recovered.scores.week < 1.0, "{recovered:?}");
        assert_eq!(
            recovered.scores.outcome(only(0, 100, 0)),
            ReadinessOutcome::Pass
        );
        let at = |week| UptimeScores {
            day: 1.0,
            week,
            month: 1.0,
        };
        assert_eq!(
            at(0.8995).outcome(only(0, 90, 0)),
            ReadinessOutcome::Pass,
            "89.95% reports as 90.0%"
        );
        assert_eq!(
            at(0.8994).outcome(only(0, 90, 0)),
            ReadinessOutcome::WeekUptimeLow
        );
    }

    #[test]
    fn a_repeated_or_earlier_slot_changes_nothing() {
        let down = Uptime::record(Some(fully_up(1000)), 1001, false, 0).unwrap();
        assert_eq!(Uptime::record(Some(down), 1001, true, 0), Some(down));
        assert_eq!(Uptime::record(Some(down), 900, true, 0), Some(down));
    }

    #[test]
    fn the_operator_sees_the_figures_the_gate_compared() {
        let scores = UptimeScores {
            day: 0.8869,
            week: 0.8995,
            month: 0.93549,
        };
        assert_eq!(
            scores.permille(),
            UptimePermille {
                day: 887,
                week: 900,
                month: 935,
            }
        );
        assert_eq!(
            UptimePermille::from(only(70, 90, 93)),
            UptimePermille {
                day: 700,
                week: 900,
                month: 930,
            }
        );
        // The per-mille comparison decides exactly like the old float one.
        for step in 0..=10_000_u32 {
            let score = f64::from(step) / 10_000.0;
            let scores = UptimeScores {
                day: 1.0,
                week: score,
                month: 1.0,
            };
            let float_low = (score * 1000.0).round() < 900.0;
            assert_eq!(
                scores.outcome(only(0, 90, 0)) == ReadinessOutcome::WeekUptimeLow,
                float_low,
                "{score}"
            );
        }
    }

    /// The wait is checked against the recorder itself: after the reported
    /// number of up slots the gate passes the window, and one slot earlier it
    /// does not. The cases include each window and a score one 0.1% step short.
    #[test]
    fn the_wait_is_exactly_the_up_slots_the_gate_needs() {
        let min = only(70, 90, 93);
        for scores in [
            UptimeScores {
                day: 0.784,
                week: 0.832,
                month: 0.914,
            },
            UptimeScores {
                day: 0.274,
                week: 0.794,
                month: 0.911,
            },
            UptimeScores {
                day: 0.69,
                week: 0.8994,
                month: 0.9294,
            },
            UptimeScores {
                day: 0.0,
                week: 0.0,
                month: 0.0,
            },
        ] {
            let wait = scores.comparison(min).wait_secs;
            for (secs, low) in [
                (wait.day, ReadinessOutcome::DayUptimeLow),
                (wait.week, ReadinessOutcome::WeekUptimeLow),
                (wait.month, ReadinessOutcome::MonthUptimeLow),
            ] {
                assert_eq!(secs % UPTIME_SLOT_SECS, 0);
                let after = |slots: u64| {
                    let mut uptime = with_scores(scores, 0);
                    for slot in 1..=slots {
                        uptime = Uptime::record(Some(uptime), slot, true, 0).unwrap();
                    }
                    let only_this = |s: UptimeScores| match low {
                        ReadinessOutcome::DayUptimeLow => s.outcome(only(min.day, 0, 0)),
                        ReadinessOutcome::WeekUptimeLow => s.outcome(only(0, min.week, 0)),
                        _ => s.outcome(only(0, 0, min.month)),
                    };
                    only_this(uptime.scores)
                };
                let slots = secs / UPTIME_SLOT_SECS;
                assert_eq!(after(slots), ReadinessOutcome::Pass, "{scores:?} {low:?}");
                if slots > 0 {
                    assert_eq!(after(slots - 1), low, "{scores:?} {low:?}");
                }
            }
        }
        // A passing window needs no wait.
        let passing = UptimeScores {
            day: 0.975,
            week: 0.958,
            month: 0.941,
        };
        assert_eq!(
            passing.comparison(min).wait_secs,
            UptimeWaitSecs {
                day: 0,
                week: 0,
                month: 0
            }
        );
    }

    /// The 70/90/87% minimums Fedi publishes.
    const LIVE: MinUptimePercent = MinUptimePercent {
        day: 70,
        week: 90,
        month: 87,
    };

    /// A new MG's history after `slots` slots from its first up one, up when
    /// `up(n)` for slot `n` from 1, recorded under `min_history_days`.
    fn new_history(slots: u64, up: impl Fn(u64) -> bool, min_history_days: u32) -> Uptime {
        let mut uptime = Uptime::record(None, 1000, true, min_history_days).unwrap();
        for n in 2..=slots {
            uptime = Uptime::record(Some(uptime), 999 + n, up(n), min_history_days).unwrap();
        }
        uptime
    }

    /// Down the first 3 hours of every day after the first slot: up 87.5%.
    fn down_three_hours_a_day(n: u64) -> bool {
        n == 1 || (n - 1) % DAY >= 3 * HOUR
    }

    /// The required history the scores were last replaced for.
    fn proven_days(uptime: &Uptime) -> u32 {
        match uptime.history {
            UptimeHistory::Measuring(measured) => measured.proven_days,
            UptimeHistory::UpgradePending { .. } => panic!("{uptime:?}"),
        }
    }

    /// The share of slots 1..=slots that are up, worked out on its own.
    fn share(slots: u64, up: impl Fn(u64) -> bool) -> f64 {
        (1..=slots).filter(|&n| up(n)).count() as f64 / slots as f64
    }

    /// The mean of slots 1..=slots, each weighted by how much a moving
    /// average with a `days` time constant still holds of it at the end:
    /// what a bias-corrected average must equal, worked out on its own.
    fn weighted_mean(slots: u64, days: f64, up: impl Fn(u64) -> bool) -> f64 {
        let keep = (-1.0 / (days * DAY as f64)).exp();
        let (mut sum, mut total) = (0.0, 0.0);
        for n in 1..=slots {
            let weight = keep.powi(i32::try_from(slots - n).unwrap());
            sum += weight * if up(n) { 1.0 } else { 0.0 };
            total += weight;
        }
        sum / total
    }

    /// The head start lets an MG down 3 hours every day pass the live
    /// minimums after a week. A required history judges the share of its own
    /// slots that were up, 87.5%, and the scores carry on from there.
    #[test]
    fn a_required_history_judges_the_slots_without_the_head_start() {
        let head_start = new_history(7 * DAY, down_three_hours_a_day, 0);
        assert_eq!(proven_days(&head_start), 0);
        let gate = UptimeGate::new(Some(head_start), 0);
        assert_eq!(gate.history_wait_secs, 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::Pass);

        let proven = new_history(7 * DAY, down_three_hours_a_day, 7);
        assert_eq!(proven_days(&proven), 7);
        let real = share(7 * DAY, down_three_hours_a_day);
        assert!((real - 0.875).abs() < 0.001, "{real}");
        for (score, days) in [
            (proven.scores.day, 1.0),
            (proven.scores.week, 7.0),
            (proven.scores.month, 30.0),
        ] {
            // The day is shorter than the history: its average alone.
            let mean = weighted_mean(7 * DAY, days, down_three_hours_a_day);
            let expected = if days < 7.0 { mean } else { real.min(mean) };
            assert!(
                (score - expected).abs() < 1e-9,
                "{days}: {score} vs {expected}"
            );
        }
        let gate = UptimeGate::new(Some(proven), 7);
        assert_eq!(gate.history_wait_secs, 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::WeekUptimeLow);
        assert_eq!(
            gate.comparison(LIVE).unwrap().scores,
            proven.scores.permille(),
            "the operator sees the scores the gate compared"
        );
        // The head start never returns, even without a requirement.
        assert_eq!(
            UptimeGate::new(Some(up_for(proven, DAY)), 0).outcome(LIVE),
            ReadinessOutcome::WeekUptimeLow
        );
    }

    /// An MG down all of its first day and up the next six measured 86% up,
    /// under the 90% week minimum, though the time-weighted mean of its
    /// slots, which favours recent ones, is over it. It reopens once the
    /// carried-on scores recover: the month score's 14.3% shortfall shrinks
    /// to the 13.05% that reports as 87.0% after 30 ln(14.3 / 13.05) = 2.7
    /// days up.
    #[test]
    fn a_first_day_outage_keeps_a_new_mg_closed() {
        let day_one_down = |n: u64| n == 1 || n > 1 + DAY;
        let week = new_history(7 * DAY, day_one_down, 7);
        assert_eq!(proven_days(&week), 7);
        let real = share(7 * DAY, day_one_down);
        assert!((real - 864.0 / 1008.0).abs() < 1e-12, "{real}");
        assert!(weighted_mean(7 * DAY, 7.0, day_one_down) > 0.9);
        assert!((week.scores.week - real).abs() < 1e-9, "{week:?}");
        let gate = UptimeGate::new(Some(week), 7);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::WeekUptimeLow);
        // Without the requirement the head start carries it.
        let head_start = new_history(7 * DAY, day_one_down, 0);
        assert_eq!(
            UptimeGate::new(Some(head_start), 0).outcome(LIVE),
            ReadinessOutcome::Pass
        );

        let outcome_after =
            |hours: u64| UptimeGate::new(Some(up_for(week, hours * HOUR)), 7).outcome(LIVE);
        assert_eq!(outcome_after(62), ReadinessOutcome::MonthUptimeLow);
        assert_eq!(outcome_after(67), ReadinessOutcome::Pass);
    }

    /// A new MG that is always up waits out the history and then sells, with
    /// the wait counting down slot by slot.
    #[test]
    fn a_new_mg_that_stays_up_sells_once_its_history_is_long_enough() {
        let always = |_| true;
        let first = new_history(1, always, 7);
        let gate = UptimeGate::new(Some(first), 7);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::UptimeHistoryShort);
        assert_eq!(gate.history_wait_secs, 7 * 24 * 3600 - UPTIME_SLOT_SECS);
        assert_eq!(
            gate.comparison(LIVE).unwrap().scores,
            UptimePermille {
                day: 1000,
                week: 1000,
                month: 1000
            },
            "one up slot is 100% up"
        );
        let almost = new_history(7 * DAY - 1, always, 7);
        assert_eq!(proven_days(&almost), 0);
        let gate = UptimeGate::new(Some(almost), 7);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::UptimeHistoryShort);
        assert_eq!(gate.history_wait_secs, UPTIME_SLOT_SECS);
        let week = new_history(7 * DAY, always, 7);
        assert_eq!(proven_days(&week), 7);
        assert_eq!(
            week.scores.permille(),
            UptimeScores::START.map(|_, _| 1.0).permille()
        );
        let gate = UptimeGate::new(Some(week), 7);
        assert_eq!(gate.history_wait_secs, 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::Pass);
        // Slots no daemon recorded still count towards the history's length,
        // and against its scores.
        let gap = Uptime::record(Some(first), first.slot + 7 * DAY, true, 7).unwrap();
        assert_eq!(proven_days(&gap), 7);
        let gate = UptimeGate::new(Some(gap), 7);
        assert_eq!(gate.history_wait_secs, 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::DayUptimeLow);
    }

    /// Before its first up slot a new MG has no figures: with a required
    /// history it waits the whole of it, and without one it starts at 95%
    /// as before.
    #[test]
    fn before_the_first_up_slot_the_whole_history_is_to_come() {
        let gate = UptimeGate::new(None, 7);
        assert_eq!(gate.history_wait_secs, 7 * 24 * 3600);
        assert_eq!(gate.comparison(LIVE), None);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::UptimeHistoryShort);
        let gate = UptimeGate::new(None, 0);
        assert_eq!(gate.scores, Some(UptimeScores::START));
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::Pass);
    }

    /// A real outage during the wait is reported as low uptime, which the
    /// operator is told about, not as the wait. At the end of the wait the
    /// day score is the recent average, so an outage just before it counts
    /// as fully as for an MG with a long record, though the share of up
    /// slots is high.
    #[test]
    fn an_outage_during_the_wait_reports_low_uptime() {
        // Up a day and a half, then down for the last 12 hours.
        let history = new_history(2 * DAY, |n| n <= DAY + 12 * HOUR, 7);
        let gate = UptimeGate::new(Some(history), 7);
        assert!(gate.history_wait_secs > 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::DayUptimeLow);
        assert!(gate.outcome(LIVE).needs_attention());
        assert!(!ReadinessOutcome::UptimeHistoryShort.needs_attention());
        assert!(!ReadinessOutcome::UptimeHistoryShort.passed());

        let late_outage = |n: u64| n <= 7 * DAY - 12 * HOUR;
        let week = new_history(7 * DAY, late_outage, 7);
        assert!(share(7 * DAY, late_outage) > 0.92);
        let day = weighted_mean(7 * DAY, 1.0, late_outage);
        assert!((week.scores.day - day).abs() < 1e-9, "{week:?}");
        assert_eq!(
            UptimeGate::new(Some(week), 7).outcome(LIVE),
            ReadinessOutcome::DayUptimeLow
        );
    }

    /// An upgraded history kept only its scores; measuring starts at the
    /// first slot this release records, not the last one before it, so the
    /// time an MG was stopped for the upgrade neither counts towards its wait
    /// nor makes it younger. An MG at least as old as the required history
    /// then keeps its scores and needs no wait, so a healthy one sells at
    /// once and an unhealthy one stays closed. A younger one waits the whole
    /// history from the upgrade and is judged on the slots since.
    #[test]
    fn an_upgraded_history_counts_when_the_mg_was_old_enough() {
        let week_secs = 7 * 24 * 3600;
        let last_old_slot = 5000;
        let upgrade_slot = last_old_slot + 6;
        // Seven days old at the upgrade, but not an hour before it.
        let created = upgrade_slot * UPTIME_SLOT_SECS - week_secs;
        let pending = |scores, identity_created_secs| Uptime {
            scores,
            slot: last_old_slot,
            history: UptimeHistory::UpgradePending {
                identity_created_secs,
            },
        };
        let good = UptimeScores {
            day: 0.99,
            week: 0.97,
            month: 0.96,
        };
        let poor = UptimeScores { week: 0.85, ..good };
        // Before this release records a slot, a required history is to come.
        let gate = UptimeGate::new(Some(pending(good, created)), 7);
        assert_eq!((gate.scores, gate.history_wait_secs), (None, week_secs));
        // Unless the identity was already old enough at the last recorded
        // slot: then its scores are judged, as by a run in that same slot,
        // which records nothing. (The daemon's startup hold judges them so
        // only within that slot, before it counts the time it was stopped.)
        let old = created - UPTIME_SLOT_SECS * 6;
        for (scores, outcome) in [
            (good, ReadinessOutcome::Pass),
            (poor, ReadinessOutcome::WeekUptimeLow),
        ] {
            let same_slot = Uptime::record(Some(pending(scores, old)), last_old_slot, true, 7);
            assert_eq!(same_slot, Some(pending(scores, old)));
            let gate = UptimeGate::new(same_slot, 7);
            assert_eq!((gate.scores, gate.history_wait_secs), (Some(scores), 0));
            assert_eq!(gate.outcome(LIVE), outcome);
            let next = Uptime::record(same_slot, upgrade_slot, true, 7).unwrap();
            assert_eq!(UptimeGate::new(Some(next), 7).outcome(LIVE), outcome);
        }
        assert_eq!(
            UptimeGate::new(Some(pending(good, created)), 0).scores,
            Some(good)
        );

        for created in [created, 0] {
            let upgraded =
                Uptime::record(Some(pending(good, created)), upgrade_slot, true, 7).unwrap();
            assert_eq!(
                UptimeGate::new(Some(upgraded), 7).history_wait_secs,
                0,
                "{created}"
            );
            let missed = Uptime::record(
                Some(with_scores(good, last_old_slot)),
                upgrade_slot,
                true,
                0,
            )
            .unwrap();
            assert_eq!(upgraded.scores, missed.scores, "the stop counts as down");
            assert_eq!(
                UptimeGate::new(Some(upgraded), 7).outcome(LIVE),
                ReadinessOutcome::Pass
            );
            let poor = Uptime::record(Some(pending(poor, created)), upgrade_slot, true, 7).unwrap();
            assert_eq!(
                UptimeGate::new(Some(poor), 7).outcome(LIVE),
                ReadinessOutcome::WeekUptimeLow
            );
        }

        let young =
            Uptime::record(Some(pending(good, created + 1)), upgrade_slot, true, 7).unwrap();
        assert_eq!(
            young.history,
            UptimeHistory::Measuring(MeasuredUptime {
                origin: UptimeOrigin::Upgrade {
                    age_secs: week_secs - 1
                },
                since: upgrade_slot - 1,
                up_slots: 1,
                recent: young_recent(),
                proven_days: 0,
            })
        );
        let gate = UptimeGate::new(Some(young), 7);
        assert_eq!(gate.history_wait_secs, week_secs - UPTIME_SLOT_SECS);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::UptimeHistoryShort);
        let mut since = young;
        for n in 2..=7 * DAY {
            since = Uptime::record(
                Some(since),
                upgrade_slot - 1 + n,
                down_three_hours_a_day(n),
                7,
            )
            .unwrap();
        }
        assert_eq!(proven_days(&since), 7);
        let gate = UptimeGate::new(Some(since), 7);
        assert_eq!(gate.history_wait_secs, 0);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::WeekUptimeLow);
    }

    /// A slot that could not be recorded fails a required history whatever
    /// the minimums, and without one compares as zeros as before.
    #[test]
    fn an_unrecorded_slot_keeps_a_required_history_closed() {
        let off = only(0, 0, 0);
        assert_eq!(
            UptimeGate::unrecorded(7).outcome(off),
            ReadinessOutcome::UptimeHistoryShort
        );
        assert_eq!(
            UptimeGate::unrecorded(7).outcome(LIVE),
            ReadinessOutcome::DayUptimeLow
        );
        assert_eq!(
            UptimeGate::unrecorded(0).outcome(off),
            ReadinessOutcome::Pass
        );
        assert_eq!(
            UptimeGate::unrecorded(0).outcome(LIVE),
            ReadinessOutcome::DayUptimeLow
        );
    }

    /// A history proven for a shorter requirement is not proven for a longer
    /// one: it waits out the rest, judged on what it measured, and is
    /// replaced again once that long.
    #[test]
    fn a_longer_requirement_waits_out_the_rest_of_the_history() {
        let always = |_| true;
        let day = new_history(DAY, always, 1);
        assert_eq!(proven_days(&day), 1);
        assert_eq!(
            UptimeGate::new(Some(day), 1).outcome(LIVE),
            ReadinessOutcome::Pass
        );
        let next = Uptime::record(Some(day), day.slot + 1, true, 7).unwrap();
        assert_eq!(proven_days(&next), 1);
        let gate = UptimeGate::new(Some(next), 7);
        assert_eq!(gate.outcome(LIVE), ReadinessOutcome::UptimeHistoryShort);
        assert_eq!(
            gate.history_wait_secs,
            (7 * DAY - DAY - 1) * UPTIME_SLOT_SECS
        );
        let week = up_for_under(next, 7 * DAY - DAY - 1, 7);
        assert_eq!(proven_days(&week), 7);
        assert_eq!(
            UptimeGate::new(Some(week), 7).outcome(LIVE),
            ReadinessOutcome::Pass
        );
        // A shorter requirement after a longer one needs nothing more.
        assert_eq!(UptimeGate::new(Some(week), 3).history_wait_secs, 0);
    }

    /// `slots` more up slots, recorded under `min_history_days`.
    fn up_for_under(mut uptime: Uptime, slots: u64, min_history_days: u32) -> Uptime {
        for _ in 0..slots {
            uptime = Uptime::record(Some(uptime), uptime.slot + 1, true, min_history_days).unwrap();
        }
        uptime
    }

    /// Which slots of a history are up, by number from 1.
    type Pattern<'a> = &'a dyn Fn(u64) -> bool;

    /// While a history is measured, the up time each window needs is checked
    /// against the recorder: after the reported up slots the gate passes the
    /// window, and one slot earlier it does not, whether the window passes
    /// before the history is long enough or only after the scores carry on.
    #[test]
    fn the_wait_while_measuring_is_exactly_the_up_slots_needed() {
        let cases: [(u64, Pattern, u32); 4] = [
            // One up slot and one down.
            (2, &|n| n == 1, 7),
            // Down all of the first day, three days in.
            (3 * DAY, &|n| n == 1 || n > 1 + DAY, 7),
            // Up a day and a half, then down 12 hours.
            (2 * DAY, &|n| n <= DAY + 12 * HOUR, 7),
            // Half a day up, then most of a day down, under a month.
            (2 * DAY, &|n| !(12 * HOUR..=2 * DAY - 3).contains(&n), 30),
        ];
        for (slots, up, days) in cases {
            let history = new_history(slots, up, days);
            let gate = UptimeGate::new(Some(history), days);
            assert!(gate.history_wait_secs > 0);
            let wait = gate.comparison(LIVE).unwrap().wait_secs;
            for (secs, check) in [
                (wait.day, only(LIVE.day, 0, 0)),
                (wait.week, only(0, LIVE.week, 0)),
                (wait.month, only(0, 0, LIVE.month)),
            ] {
                assert_eq!(secs % UPTIME_SLOT_SECS, 0);
                let after = |ups: u64| {
                    UptimeGate::new(Some(up_for_under(history, ups, days)), days)
                        .scores
                        .unwrap()
                        .outcome(check)
                };
                let ups = secs / UPTIME_SLOT_SECS;
                assert_eq!(
                    after(ups),
                    ReadinessOutcome::Pass,
                    "{slots} {days} {check:?}"
                );
                if ups > 0 {
                    assert_ne!(
                        after(ups - 1),
                        ReadinessOutcome::Pass,
                        "{slots} {days} {check:?}"
                    );
                }
            }
        }
        // One up slot and one down clears every window long before a month.
        let gate = UptimeGate::new(Some(new_history(2, |n| n == 1, 7)), 7);
        let wait = gate.comparison(LIVE).unwrap().wait_secs;
        assert!(wait.month < gate.history_wait_secs, "{wait:?}");
    }

    /// The recent averages after one up slot from zero.
    fn young_recent() -> UptimeScores {
        UptimeScores::ZERO.map(|_, days| 1.0 - (-1.0 / (days * DAY as f64)).exp())
    }

    /// A requirement published after an MG has run for a while converts its
    /// history at the next slot, from all it measured since its first up slot.
    #[test]
    fn a_requirement_published_later_judges_everything_measured() {
        let day_one_down = |n: u64| n == 1 || n > 1 + DAY;
        let month = new_history(30 * DAY, day_one_down, 0);
        let UptimeHistory::Measuring(measured) = month.history else {
            panic!("{month:?}");
        };
        assert_eq!(measured.up_slots, 30 * DAY - DAY);
        let next = Uptime::record(Some(month), month.slot + 1, true, 7).unwrap();
        assert_eq!(proven_days(&next), 7);
        // Longer than every window: each is its moving average alone.
        let mean = weighted_mean(30 * DAY + 1, 30.0, |n| n == 1 || n > 1 + DAY);
        assert!((next.scores.month - mean).abs() < 1e-9, "{next:?}");
        assert!(
            (next.scores.month - month.scores.month).abs() > 0.001,
            "the head start is gone"
        );
    }

    /// An MG down for ten days after its first up slot and then up for two
    /// months passes every window. A requirement published then judges each
    /// window on its own slots, not on the share of the whole history that
    /// was up, 86%, which would close it for weeks.
    #[test]
    fn a_requirement_published_later_does_not_hold_an_old_outage_against_it() {
        let early_outage = |n: u64| n == 1 || n > 1 + 10 * DAY;
        let history = new_history(70 * DAY, early_outage, 0);
        assert_eq!(
            UptimeGate::new(Some(history), 0).outcome(LIVE),
            ReadinessOutcome::Pass
        );
        assert!(share(70 * DAY, early_outage) < 0.86);
        for min_history_days in [7, 14, 30] {
            let next =
                Uptime::record(Some(history), history.slot + 1, true, min_history_days).unwrap();
            assert_eq!(proven_days(&next), min_history_days);
            let pattern = |n: u64| n == 70 * DAY + 1 || early_outage(n);
            for (score, days) in [
                (next.scores.day, 1.0),
                (next.scores.week, 7.0),
                (next.scores.month, 30.0),
            ] {
                let mean = weighted_mean(70 * DAY + 1, days, pattern);
                assert!((score - mean).abs() < 1e-9, "{days}: {score} vs {mean}");
            }
            assert!(next.scores.week > 0.999, "{next:?}");
            let gate = UptimeGate::new(Some(next), min_history_days);
            assert_eq!(gate.outcome(LIVE), ReadinessOutcome::Pass);
            assert_eq!(
                gate.comparison(LIVE).unwrap().wait_secs,
                UptimeWaitSecs {
                    day: 0,
                    week: 0,
                    month: 0
                }
            );
            // A longer requirement later does not either.
            let longer = Uptime::record(Some(next), next.slot + 1, true, 30).unwrap();
            assert_eq!(
                UptimeGate::new(Some(longer), 30).outcome(LIVE),
                ReadinessOutcome::Pass
            );
        }
    }

    /// An MG that was always up keeps every score within 0 to 1, as stored,
    /// when a requirement converts its history, whatever its length.
    #[test]
    fn an_always_up_history_converts_to_scores_within_range() {
        for slots in [
            2,
            DAY - 1,
            DAY,
            DAY + 1,
            1295,
            7 * DAY,
            4320,
            30 * DAY + 1,
            90 * DAY,
        ] {
            let history = new_history(slots, |_| true, 0);
            for min_history_days in [1, 7, 30] {
                let next = Uptime::record(Some(history), history.slot + 1, true, min_history_days)
                    .unwrap();
                for score in [next.scores.day, next.scores.week, next.scores.month] {
                    assert!((0.0..=1.0).contains(&score), "{slots} {next:?}");
                }
            }
        }
    }

    /// Under a month's requirement, an MG down its first ten days and up the
    /// next twenty is judged low on the month, where the outage is, but not
    /// on the day or the week, which it was up for.
    #[test]
    fn a_long_requirement_judges_short_windows_on_their_own_slots() {
        let early_outage = |n: u64| n == 1 || n > 1 + 10 * DAY;
        let month = new_history(30 * DAY, early_outage, 30);
        assert_eq!(proven_days(&month), 30);
        assert!(month.scores.day > 0.999, "{month:?}");
        let mean = weighted_mean(30 * DAY, 7.0, early_outage);
        assert!((month.scores.week - mean).abs() < 1e-9, "{month:?}");
        assert!(month.scores.week > 0.95, "{month:?}");
        let real = share(30 * DAY, early_outage);
        assert!((month.scores.month - real).abs() < 1e-9, "{month:?}");
        assert_eq!(
            UptimeGate::new(Some(month), 30).outcome(LIVE),
            ReadinessOutcome::MonthUptimeLow
        );
    }

    /// Only a report that fails nothing but the history wait waits for the
    /// next slot; any other failure is retried every minute.
    #[test]
    fn only_the_history_wait_alone_keeps_the_slot_interval() {
        let report = ReadinessReport {
            checked_at_ms: 0,
            relay: ReadinessOutcome::Pass,
            discovery: ReadinessOutcome::Pass,
            bitcoin: ReadinessOutcome::Pass,
            version: ReadinessOutcome::NotApplicable,
            pressure: ReadinessOutcome::NotApplicable,
            host_pressure: None,
            max_host_pressure: None,
            ordering_latency: ReadinessOutcome::NotApplicable,
            ordering_latency_6h_ms: None,
            max_ordering_latency_6h_ms: None,
            uptime: ReadinessOutcome::UptimeHistoryShort,
            uptime_comparison: None,
            uptime_history_wait_secs: 3600,
        };
        assert!(!report.ready());
        assert!(report.only_waiting_for_uptime_history());
        for failing in [
            ReadinessReport {
                bitcoin: ReadinessOutcome::BitcoinSyncing,
                ..report
            },
            ReadinessReport {
                version: ReadinessOutcome::MgVersionTooOld,
                ..report
            },
            ReadinessReport {
                uptime: ReadinessOutcome::DayUptimeLow,
                ..report
            },
            ReadinessReport {
                uptime: ReadinessOutcome::Pass,
                ..report
            },
        ] {
            assert!(!failing.only_waiting_for_uptime_history(), "{failing:?}");
        }
    }

    #[test]
    fn the_report_carries_the_uptime_comparison() {
        let report = ReadinessReport {
            checked_at_ms: 1,
            relay: ReadinessOutcome::Pass,
            discovery: ReadinessOutcome::Pass,
            bitcoin: ReadinessOutcome::Pass,
            version: ReadinessOutcome::NotApplicable,
            pressure: ReadinessOutcome::NotApplicable,
            host_pressure: None,
            max_host_pressure: None,
            ordering_latency: ReadinessOutcome::NotApplicable,
            ordering_latency_6h_ms: None,
            max_ordering_latency_6h_ms: None,
            uptime: ReadinessOutcome::WeekUptimeLow,
            uptime_comparison: Some(UptimeComparison {
                scores: UptimePermille {
                    day: 887,
                    week: 899,
                    month: 935,
                },
                minimums: UptimePermille::from(only(70, 90, 93)),
                wait_secs: UptimeWaitSecs {
                    day: 0,
                    week: 3000,
                    month: 0,
                },
            }),
            // Four days of a required history to go.
            uptime_history_wait_secs: 345_600,
        };
        assert_eq!(
            serde_json::to_value(report).ok(),
            Some(serde_json::json!({
                "checked_at_ms": 1,
                "relay": "pass",
                "discovery": "pass",
                "bitcoin": "pass",
                "version": "not_applicable",
                "pressure": "not_applicable",
                "host_pressure": null,
                "max_host_pressure": null,
                "ordering_latency": "not_applicable",
                "ordering_latency_6h_ms": null,
                "max_ordering_latency_6h_ms": null,
                "uptime": "uptime_7d_low",
                "uptime_comparison": {
                    "scores": { "1d": 887, "7d": 899, "30d": 935 },
                    "minimums": { "1d": 700, "7d": 900, "30d": 930 },
                    "wait_secs": { "1d": 0, "7d": 3000, "30d": 0 },
                },
                "uptime_history_wait_secs": 345_600,
            }))
        );
    }

    #[test]
    fn only_the_prerequisites_decide_whether_a_slot_is_up() {
        let report = ReadinessReport {
            checked_at_ms: 0,
            relay: ReadinessOutcome::Pass,
            discovery: ReadinessOutcome::NotApplicable,
            bitcoin: ReadinessOutcome::Pass,
            version: ReadinessOutcome::Pass,
            pressure: ReadinessOutcome::NotApplicable,
            host_pressure: None,
            max_host_pressure: None,
            ordering_latency: ReadinessOutcome::NotApplicable,
            ordering_latency_6h_ms: None,
            max_ordering_latency_6h_ms: None,
            uptime: ReadinessOutcome::WeekUptimeLow,
            uptime_comparison: None,
            uptime_history_wait_secs: 0,
        };
        assert!(report.prerequisites_passed());
        assert!(!report.ready());
        // A release below the policy minimum closes the gate, but the MG
        // still serves its seats, so its slots stay up.
        let too_old = ReadinessReport {
            version: ReadinessOutcome::MgVersionTooOld,
            pressure: ReadinessOutcome::NotApplicable,
            host_pressure: None,
            max_host_pressure: None,
            uptime: ReadinessOutcome::Pass,
            ..report
        };
        assert!(too_old.prerequisites_passed());
        assert!(!too_old.ready());
        // Slow ordering closes the gate the same way.
        let slow = ReadinessReport {
            version: ReadinessOutcome::Pass,
            ordering_latency: ReadinessOutcome::OrderingLatencyHigh,
            ordering_latency_6h_ms: Some(20_800),
            max_ordering_latency_6h_ms: Some(5_000),
            ..too_old
        };
        assert!(slow.prerequisites_passed());
        assert!(!slow.ready());
        // Running seats with no average yet leave it open.
        assert!(
            ReadinessReport {
                ordering_latency: ReadinessOutcome::NotApplicable,
                ordering_latency_6h_ms: None,
                ..slow
            }
            .ready()
        );
        assert!(
            ReadinessReport {
                version: ReadinessOutcome::Pass,
                ..too_old
            }
            .ready()
        );
    }

    /// Releases compare by SemVer precedence: 0.1.10 is newer than 0.1.9
    /// although it sorts before it as text, a pre-release is older than its
    /// release, and build metadata does not count.
    #[test]
    fn the_version_check_compares_releases_against_the_minimum() {
        let version = |v: &str| v.parse::<MgVersion>().unwrap();
        let minimum = version("0.1.9");
        for (current, expected) in [
            ("0.1.8", ReadinessOutcome::MgVersionTooOld),
            ("0.1.9-rc.1", ReadinessOutcome::MgVersionTooOld),
            ("0.1.9", ReadinessOutcome::Pass),
            ("0.1.9+build.1", ReadinessOutcome::Pass),
            ("0.1.10", ReadinessOutcome::Pass),
            ("1.0.0", ReadinessOutcome::Pass),
        ] {
            assert_eq!(
                version_outcome(&version(current), Some(&minimum)),
                expected,
                "{current}"
            );
        }
        assert_eq!(
            version_outcome(&version("0.1.9"), Some(&version("0.1.9+build.1"))),
            ReadinessOutcome::Pass
        );
        assert_eq!(
            version_outcome(&version("0.0.1"), None),
            ReadinessOutcome::NotApplicable
        );
        assert_eq!(this_mg_version().to_string(), env!("CARGO_PKG_VERSION"));
    }

    /// Unreadable counters, a history that cannot be stored, or no measured
    /// interval fail the check, and otherwise the averages decide against
    /// the maximums.
    #[test]
    fn pressure_fails_closed() {
        let max = HostPressure::from(MaxPressurePercent::default());
        let last = PressureSample {
            at: UNIX_EPOCH + Duration::from_secs(1_000_000),
            totals: PressureTotals {
                cpu_us: 5,
                io_us: 5,
                memory_us: 5,
            },
        };
        let averages = |cpu_6h: f64| host_pressure::PressureAverages {
            cpu: host_pressure::ResourceAverages {
                six_hours: cpu_6h,
                three_and_a_half_days: 0.01,
            },
            io: host_pressure::ResourceAverages {
                six_hours: 0.01,
                three_and_a_half_days: 0.01,
            },
            memory: host_pressure::ResourceAverages {
                six_hours: 0.01,
                three_and_a_half_days: 0.01,
            },
            weights: host_pressure::AverageWeights {
                six_hours: 1.0,
                three_and_a_half_days: 1.0,
            },
        };
        let state = |averages| Some(PressureState { last, averages });
        let (low, high) = (averages(0.01), averages(0.2));
        let reported = |averages| Some(HostPressure::from(averages));
        // A history that cannot be stored or read fails as unreadable
        // counters do, not as a history still measuring.
        assert_eq!(
            pressure_outcome(Err(anyhow::anyhow!("database is locked")), true, max),
            (ReadinessOutcome::HostPressureUnavailable, None)
        );
        assert_eq!(
            pressure_outcome(Ok(None), false, max),
            (ReadinessOutcome::HostPressureUnavailable, None)
        );
        assert_eq!(
            pressure_outcome(Ok(state(Some(low))), false, max),
            (ReadinessOutcome::HostPressureUnavailable, None)
        );
        assert_eq!(
            pressure_outcome(Ok(state(None)), true, max),
            (ReadinessOutcome::HostPressureMeasuring, None)
        );
        assert_eq!(
            pressure_outcome(Ok(state(Some(high))), true, max),
            (ReadinessOutcome::SixHourPressureHigh, reported(high))
        );
        assert_eq!(
            pressure_outcome(Ok(state(Some(low))), true, max),
            (ReadinessOutcome::Pass, reported(low))
        );
    }

    /// The journaled run decodes as the telemetry collector reads it.
    #[test]
    fn a_journaled_run_decodes_as_the_shared_readiness_event() {
        use fedi_decentralized_service_manifold_guardian::SeatReadinessEvent;
        use tracing_subscriber::layer::SubscriberExt as _;

        let directory = tempfile::tempdir().unwrap();
        let subscriber =
            tracing_subscriber::registry().with(safe_tracing::layer(directory.path()).unwrap());
        let report = ReadinessReport {
            checked_at_ms: 1,
            relay: ReadinessOutcome::Pass,
            discovery: ReadinessOutcome::NotApplicable,
            bitcoin: ReadinessOutcome::Pass,
            version: ReadinessOutcome::MgVersionTooOld,
            pressure: ReadinessOutcome::SixHourPressureHigh,
            host_pressure: Some(HostPressure {
                cpu: PressurePermille {
                    six_hours: 213,
                    three_and_a_half_days: 87,
                },
                io: PressurePermille {
                    six_hours: 41,
                    three_and_a_half_days: 30,
                },
                memory: PressurePermille {
                    six_hours: 62,
                    three_and_a_half_days: 18,
                },
            }),
            max_host_pressure: Some(HostPressure {
                cpu: PressurePermille {
                    six_hours: 150,
                    three_and_a_half_days: 100,
                },
                io: PressurePermille {
                    six_hours: 100,
                    three_and_a_half_days: 50,
                },
                memory: PressurePermille {
                    six_hours: 700,
                    three_and_a_half_days: 650,
                },
            }),
            ordering_latency: ReadinessOutcome::OrderingLatencyHigh,
            ordering_latency_6h_ms: Some(20_771),
            max_ordering_latency_6h_ms: Some(5_000),
            uptime: ReadinessOutcome::WeekUptimeLow,
            uptime_comparison: None,
            uptime_history_wait_secs: 0,
        };
        let scores = UptimeScores {
            day: 0.9944,
            week: 0.881,
            month: 0.95,
        };
        // A run before the first up slot under a required history has no
        // scores to journal.
        let waiting = ReadinessReport {
            uptime: ReadinessOutcome::UptimeHistoryShort,
            uptime_history_wait_secs: 7 * 24 * 3600,
            ..report
        };
        tracing::subscriber::with_default(subscriber, || {
            journal_readiness(&report, Some(scores), MinUptimePercent::default());
            journal_readiness(&waiting, None, MinUptimePercent::default());
        });

        let mut records = Vec::new();
        for entry in std::fs::read_dir(directory.path()).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                for line in std::fs::read_to_string(path).unwrap().lines() {
                    records.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
                }
            }
        }
        let [record, waiting] = records.as_slice() else {
            panic!("expected two journaled runs, got {records:?}");
        };
        assert_eq!(record["fields"]["message"], SEAT_READINESS_EVENT);
        // The collector keeps only records whose timestamp parses as RFC 3339.
        humantime::parse_rfc3339(record["timestamp"].as_str().unwrap()).unwrap();
        let min = MinUptimePercent::default();
        let event = SeatReadinessEvent {
            ready: false,
            relay: "pass".into(),
            discovery: "not_applicable".into(),
            bitcoin: "pass".into(),
            version: Some("mg_version_too_old".into()),
            pressure: Some("host_pressure_6h_high".into()),
            cpu_pressure_6h_pct: Some(21.3),
            cpu_pressure_3_5d_pct: Some(8.7),
            io_pressure_6h_pct: Some(4.1),
            io_pressure_3_5d_pct: Some(3.0),
            max_cpu_pressure_6h_pct: Some(15.0),
            max_cpu_pressure_3_5d_pct: Some(10.0),
            max_io_pressure_6h_pct: Some(10.0),
            max_io_pressure_3_5d_pct: Some(5.0),
            memory_pressure_6h_pct: Some(6.2),
            memory_pressure_3_5d_pct: Some(1.8),
            max_memory_pressure_6h_pct: Some(70.0),
            max_memory_pressure_3_5d_pct: Some(65.0),
            ordering_latency: Some("ordering_latency_high".into()),
            ordering_latency_6h_ms: Some(20_771),
            max_ordering_latency_6h_ms: Some(5_000),
            uptime: Some("uptime_7d_low".into()),
            uptime_1d_pct: Some(99.4),
            uptime_7d_pct: Some(88.1),
            uptime_30d_pct: Some(95.0),
            min_uptime_1d_pct: Some(f64::from(min.day)),
            min_uptime_7d_pct: Some(f64::from(min.week)),
            min_uptime_30d_pct: Some(f64::from(min.month)),
        };
        assert_eq!(
            serde_json::from_value::<SeatReadinessEvent>(record["fields"].clone()).unwrap(),
            event
        );
        assert_eq!(
            serde_json::from_value::<SeatReadinessEvent>(waiting["fields"].clone()).unwrap(),
            SeatReadinessEvent {
                uptime: Some("uptime_history_short".into()),
                uptime_1d_pct: None,
                uptime_7d_pct: None,
                uptime_30d_pct: None,
                ..event
            }
        );
    }

    /// A new policy ends the wait at once, so a changed minimum release takes
    /// effect without waiting out the slot; a policy that can no longer
    /// change leaves the timer running instead of spinning.
    #[tokio::test]
    async fn a_policy_change_ends_the_wait_for_the_next_run() {
        let (sender, mut policy) = watch::channel(None);
        let waiting = tokio::spawn(async move {
            wait_for_next_run(Duration::from_secs(3600), &mut policy).await;
            policy
        });
        tokio::task::yield_now().await;
        sender.send_replace(None);
        let mut policy = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("a policy change ends the wait")
            .unwrap();

        drop(sender);
        let started = std::time::Instant::now();
        wait_for_next_run(Duration::from_millis(200), &mut policy).await;
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    /// The wait ends just past the start of the slot after the recorded one:
    /// at once when recording crossed into it, and never more than one slot
    /// when the clock was set back meanwhile.
    #[test]
    fn the_wait_ends_in_the_slot_after_the_recorded_one() {
        let slot = Duration::from_secs(UPTIME_SLOT_SECS);
        let second = Duration::from_secs(1);
        let start = UNIX_EPOCH + slot * 3_000_000;
        let recorded = start + Duration::from_secs(100);
        assert_eq!(
            until_slot_after(recorded, recorded),
            slot - Duration::from_secs(100) + second
        );
        assert_eq!(
            until_slot_after(recorded, start + slot + second * 5),
            Duration::ZERO
        );
        assert_eq!(
            until_slot_after(recorded, start + slot - second * 2),
            second * 3
        );
        let set_back_an_hour = recorded - Duration::from_secs(3600);
        assert_eq!(until_slot_after(recorded, set_back_an_hour), slot + second);
    }
}
