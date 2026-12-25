use std::time::Duration;

use fedimint_core::net::iroh::legacy_timeouts;
use fedimint_core::task::TaskGroup;
use fedimint_metrics::MetricsScope;
use fedimint_metrics::prometheus::{IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry};
use fedimint_server::config::driven::Features;

use super::{Joined, apply_start_features, join_run, merged_registry};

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
    assert!(legacy_timeouts());
    apply_start_features(&Features::default());
    assert!(!legacy_timeouts());
}

/// A registry like a guardian's or the process's, with one counter family.
fn counters(help: &str, series: &[(&str, u64)]) -> Registry {
    let family =
        IntCounterVec::new(Opts::new("bytes_total", help), &["endpoint"]).expect("valid metric");
    for (endpoint, bytes) in series {
        family.with_label_values(&[endpoint]).inc_by(*bytes);
    }
    let registry = MetricsScope::new_guardian().registry().clone();
    registry.register(Box::new(family)).expect("registers once");
    registry
}

fn scrape(guardian: Registry, process: Registry) -> String {
    fedimint_metrics::encode(&[&merged_registry(guardian, process)]).expect("encodes")
}

/// A family that both the guardian and the process count is served with one
/// header and every series of both, also when their help texts differ.
#[test]
fn a_family_in_both_registries_is_served_once() {
    for process_help in ["Bytes", "Another text"] {
        assert_eq!(
            scrape(
                counters("Bytes", &[("p2p", 7)]),
                counters(process_help, &[("client", 3)]),
            ),
            "# HELP fm_bytes_total Bytes\n\
             # TYPE fm_bytes_total counter\n\
             fm_bytes_total{endpoint=\"client\"} 3\n\
             fm_bytes_total{endpoint=\"p2p\"} 7\n"
        );
    }
}

/// A series that both have is served once, with the guardian's value.
#[test]
fn the_guardian_wins_a_series_in_both_registries() {
    assert_eq!(
        scrape(
            counters("Bytes", &[("p2p", 7)]),
            counters("Bytes", &[("client", 3), ("p2p", 100)]),
        ),
        "# HELP fm_bytes_total Bytes\n\
         # TYPE fm_bytes_total counter\n\
         fm_bytes_total{endpoint=\"client\"} 3\n\
         fm_bytes_total{endpoint=\"p2p\"} 7\n"
    );
}

/// A process family of another type does not touch the guardian's, and the
/// process's other families are still served.
#[test]
fn a_process_family_of_another_type_is_left_out() {
    let process = MetricsScope::new_guardian().registry().clone();
    let clash =
        IntGaugeVec::new(Opts::new("bytes_total", "Bytes"), &["endpoint"]).expect("valid metric");
    clash.with_label_values(&["client"]).set(3);
    process.register(Box::new(clash)).expect("registers once");
    let other = IntGauge::new("other", "Other").expect("valid metric");
    other.set(5);
    process.register(Box::new(other)).expect("registers once");
    assert_eq!(
        scrape(counters("Bytes", &[("p2p", 7)]), process),
        "# HELP fm_bytes_total Bytes\n\
         # TYPE fm_bytes_total counter\n\
         fm_bytes_total{endpoint=\"p2p\"} 7\n\
         # HELP fm_other Other\n\
         # TYPE fm_other gauge\n\
         fm_other 5\n"
    );
}
