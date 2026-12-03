//! Switching how the fleet's seats run while the daemon runs
//! ([`ARCH-manifold-guardian-seat-processes`](../../specs/ARCH-manifold-guardian-seat-processes.md)).
//!
//! The feature policy's `seat_runtime` decides whether seats run each in its
//! own `fedimintd` or together in the seats host, and on which store. When it
//! changes, the daemon stops every seat's child, moves the seats' stores
//! ([`crate::seat_store::prepare_seats`]), and starts the children again under
//! the new runtime. The MG process keeps running; each guardian restarts once,
//! as at a daemon restart.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fedi_decentralized_domain::{
    AdmittedFeaturePolicy, RolloutFeature, SEAT_RUNTIME_ROLLOUT, SeatRuntime,
};
use tokio::sync::watch;

use crate::facts::SeatNo;
use crate::fedimintd_features::Features;
use crate::fleet::Fleet;
use crate::rollout::RolloutSeed;
use crate::seat_process::{SeatProcessConfig, SeatProcessSpawner};
use crate::seat_store::{SeatPlacement, SeatStore};
use crate::seats_host::{HostLaunch, SeatsHost};

#[cfg(test)]
#[path = "../tests/seat_runtime.rs"]
mod tests;

/// How long the switcher waits before trying a switch a seat refused again.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// How seats run now, and the host they run in if any.
pub(crate) struct Placed {
    pub(crate) runtime: SeatRuntime,
    pub(crate) spawner: SeatProcessSpawner,
    /// Set once the daemon shuts down: nothing switches after that.
    pub(crate) closed: bool,
}

/// How often the switcher evaluates a `seat_runtime` rollout schedule
/// between publications.
const ROLLOUT_INTERVAL: Duration = Duration::from_secs(30);

/// The runtime `policy` asks of this MG at Unix time `now_secs`: its
/// `seat_runtime`, unless a `seat_runtime` rollout schedule leaves this MG
/// out, which then runs per process; per process before a policy.
pub fn wanted(
    policy: Option<&AdmittedFeaturePolicy>,
    seed: &RolloutSeed,
    now_secs: u64,
) -> SeatRuntime {
    let Some(policy) = policy else {
        return SeatRuntime::PerProcess;
    };
    let feature = seat_runtime_rollout();
    match policy.rollout().get(&feature) {
        Some(schedule) if !schedule.includes(seed.draw(&feature), now_secs) => {
            SeatRuntime::PerProcess
        }
        _ => policy.seat_runtime(),
    }
}

fn seat_runtime_rollout() -> RolloutFeature {
    RolloutFeature::new(SEAT_RUNTIME_ROLLOUT).expect("a valid feature name")
}

/// [`wanted`] for this daemon now. Only the bundled binary can host seats:
/// a test spawner runs every seat per process.
pub(crate) fn wanted_now(
    base: &SeatProcessSpawner,
    policy: Option<&AdmittedFeaturePolicy>,
    seed: &RolloutSeed,
) -> SeatRuntime {
    if !matches!(base, SeatProcessSpawner::Bundled) {
        return SeatRuntime::PerProcess;
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    wanted(policy, seed, now_secs)
}

/// Move every stopped seat's store where `runtime` runs it, and return the
/// spawner its seats then start with. A seat whose store could not leave the
/// shared store makes every seat run in the seats host
/// ([`SeatPlacement::new`]).
pub(crate) async fn place(
    process: &SeatProcessConfig,
    seats: &[SeatNo],
    runtime: SeatRuntime,
    base: &SeatProcessSpawner,
    features: watch::Receiver<Features>,
) -> anyhow::Result<SeatProcessSpawner> {
    let shared_in_use =
        crate::seat_store::prepare_seats(process, seats, SeatStore::of_runtime(runtime)).await?;
    let placement = SeatPlacement::new(runtime, shared_in_use);
    if shared_in_use && placement.new_seats == SeatStore::PerSeat {
        tracing::warn!(
            ?runtime,
            "Seats whose stores could not move back run in the seats host from the shared store"
        );
    }
    tracing::info!(?runtime, "seats run as configured by the feature policy");
    if !placement.hosted || !matches!(base, SeatProcessSpawner::Bundled) {
        return Ok(base.clone());
    }
    Ok(SeatProcessSpawner::Hosted(SeatsHost::new(
        process.clone(),
        HostLaunch::new(process, placement.open_shared),
        placement.new_seats,
        features,
    )))
}

/// Follow the feature policy's `seat_runtime` and its rollout schedule, and
/// switch the fleet's seats to the runtime they ask of this MG, until the
/// daemon shuts down. A switch that a seat refuses (its DKG runs, or a
/// transfer moves it) is tried again after [`RETRY_AFTER`].
pub fn spawn_switcher(
    fleet: Arc<Fleet>,
    mut policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut policy_open = true;
        loop {
            let (to, scheduled) = {
                let current = policy.borrow_and_update();
                let scheduled = current
                    .as_ref()
                    .is_some_and(|policy| policy.rollout().get(&seat_runtime_rollout()).is_some());
                let to = wanted_now(fleet.base_spawner(), current.as_ref(), fleet.rollout_seed());
                (to, scheduled)
            };
            let retry = match fleet.switch_seat_runtime(to).await {
                Ok(Switched::Done | Switched::Already) => false,
                Ok(Switched::Closed) => return,
                Ok(Switched::Refused) => true,
                Err(error) => {
                    tracing::warn!(
                        ?to,
                        error = format_args!("{error:#}"),
                        "seat runtime switch failed"
                    );
                    true
                }
            };
            // A schedule moves with time, not only with publications.
            let wake = if retry {
                Some(RETRY_AFTER)
            } else {
                scheduled.then_some(ROLLOUT_INTERVAL)
            };
            tokio::select! {
                changed = policy.changed(), if policy_open => policy_open = changed.is_ok(),
                () = tokio::time::sleep(wake.unwrap_or_default()), if wake.is_some() => {}
                () = std::future::pending(), if !policy_open && wake.is_none() => {}
            }
        }
    })
}

/// The outcome of [`Fleet::switch_seat_runtime`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Switched {
    /// The seats now run under the new runtime.
    Done,
    /// They already did.
    Already,
    /// A seat could not stop now; every seat runs as before.
    Refused,
    /// The daemon is shutting down.
    Closed,
}
