use std::time::Duration;

use fedimint_core::net::iroh::iroh_idle_timeout;
use fedimint_core::task::TaskGroup;
use fedimint_server::config::driven::Features;

use super::{Joined, apply_start_features, join_run};

const BOUND: Duration = Duration::from_millis(300);

/// A task that ignores shutdown keeps the run from ending: the join reports
/// it wedged at the bound instead of returning as if the run had ended.
#[tokio::test]
async fn a_task_that_ignores_shutdown_wedges_the_run() {
    let task_group = TaskGroup::new();
    task_group
        .make_subgroup()
        .spawn("ignores shutdown", |_| std::future::pending::<()>());
    task_group.shutdown();
    let started = std::time::Instant::now();
    assert_eq!(join_run(task_group, BOUND).await, Joined::Wedged);
    assert!(started.elapsed() >= BOUND);
}

/// Tasks that end on shutdown let the run end, and a panicked one counts as
/// ended.
#[tokio::test]
async fn tasks_that_end_on_shutdown_release_the_run() {
    let task_group = TaskGroup::new();
    task_group.spawn_cancellable("cancellable", std::future::pending::<()>());
    task_group.shutdown();
    assert_eq!(join_run(task_group, BOUND).await, Joined::Clean);

    let task_group = TaskGroup::new();
    task_group.spawn("panics", |_| async { panic!("seat task panicked") });
    task_group.shutdown();
    assert_eq!(join_run(task_group, BOUND).await, Joined::Panicked);
}

/// A seat start applies the start-time switches it carries, both ways, as a
/// separate `fedimintd` started with them would: a policy change reaches the
/// next seat started in a host that keeps running.
#[test]
fn a_seat_start_applies_its_start_time_switches() {
    let legacy = Features {
        iroh_legacy_timeouts: true,
        ..Features::default()
    };
    apply_start_features(&legacy);
    assert_eq!(iroh_idle_timeout(), Duration::from_secs(60));
    apply_start_features(&Features::default());
    assert_eq!(iroh_idle_timeout(), Duration::from_secs(5));
}
