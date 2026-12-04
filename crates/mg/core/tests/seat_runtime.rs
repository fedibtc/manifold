//! Tests for the runtime a policy asks of this MG.

use fedi_decentralized_domain::{AdmittedSetupPaymentFederations, SeatRuntime};

use super::*;

fn policy(fields: serde_json::Value) -> AdmittedFeaturePolicy {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
        "seat_runtime": "single_process_shared_db",
    });
    content
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    AdmittedSetupPaymentFederations::parse(content.to_string().as_bytes())
        .expect("test policy parses")
        .features()
        .clone()
}

/// The seed whose `seat_runtime` draw is 3,521,439,432
/// (`rollout::tests::draws_follow_the_pinned_format`): 81.99% of the draw
/// range, so a schedule selects this MG from 82% on.
fn seed() -> RolloutSeed {
    RolloutSeed::for_test(std::array::from_fn(|index| u8::try_from(index).unwrap()))
}

#[test]
fn without_a_schedule_every_mg_runs_the_published_runtime() {
    assert_eq!(
        wanted(Some(&policy(serde_json::json!({}))), &seed(), 0),
        SeatRuntime::SingleProcessSharedDb
    );
    assert_eq!(wanted(None, &seed(), 0), SeatRuntime::PerProcess);
}

/// Just below its draw a schedule leaves the MG per process; at it, the MG
/// runs the published runtime. Another feature's schedule changes nothing.
#[test]
fn a_schedule_selects_the_mg_from_its_draw_on() {
    let at = |percent: u8| policy(serde_json::json!({"rollout": {"seat_runtime": [[0, percent]]}}));
    assert_eq!(wanted(Some(&at(81)), &seed(), 0), SeatRuntime::PerProcess);
    assert_eq!(
        wanted(Some(&at(82)), &seed(), 0),
        SeatRuntime::SingleProcessSharedDb
    );
    let other = policy(serde_json::json!({"rollout": {"other": [[0, 0]]}}));
    assert_eq!(
        wanted(Some(&other), &seed(), 0),
        SeatRuntime::SingleProcessSharedDb
    );
}

/// On a ramp from 0% at 1000 s to 100% at 2000 s, the percentage passes the
/// draw (81.99%) between 1819 s (81.9%) and 1820 s (82.0%).
#[test]
fn a_ramp_selects_the_mg_once_it_passes_the_draw() {
    let ramp = policy(serde_json::json!({
        "rollout": {"seat_runtime": [[1000, 0], [2000, 100]]}
    }));
    assert_eq!(wanted(Some(&ramp), &seed(), 1819), SeatRuntime::PerProcess);
    assert_eq!(
        wanted(Some(&ramp), &seed(), 1820),
        SeatRuntime::SingleProcessSharedDb
    );
}
