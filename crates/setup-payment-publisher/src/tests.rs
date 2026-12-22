//! Tests for production publisher safety and orchestration.

use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use fedimint_core::PeerId;
use fedimint_core::config::FederationId;
use fedimint_core::invite_code::InviteCode as FedimintInviteCode;
use fedimint_core::util::SafeUrl;
use tempfile::TempDir;

use fedi_decentralized_domain::MinUptimePercent;

use super::*;

const POLICY_FIXTURE: &str = include_str!("../testdata/valid-policy.json");
const OPERATOR_TEMPLATE: &str = include_str!("../example-policy.json");
const TEST_SECRET: &str = "0000000000000000000000000000000000000000000000000000000000000001";
const RUN_REAL_RELAY_TESTS_ENV: &str = "DEV_DEFE_RUN_REAL_NOSTR_RELAY_TESTS";

fn public_invite(index: u16) -> String {
    FedimintInviteCode::new(
        SafeUrl::parse(&format!("https://guardian-{index}.example/"))
            .expect("fixture URL is valid"),
        PeerId::from(0),
        FederationId::from_str(&format!("{index:064x}")).expect("fixture federation ID is valid"),
        None,
    )
    .to_string()
}

fn write_policy(temp: &TempDir, content: &str) -> PathBuf {
    let path = temp.path().join("policy.json");
    std::fs::write(&path, content).unwrap();
    path
}

fn valid_content() -> SetupPaymentFederationsContent {
    serde_json::from_str(POLICY_FIXTURE).expect("golden policy parses")
}

fn content_with_invites(invites: Vec<String>) -> SetupPaymentFederationsContent {
    let mut value: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    value["federations"] = serde_json::json!(invites);
    serde_json::from_value(value).unwrap()
}

fn test_keys() -> Keys {
    Keys::parse(TEST_SECRET).unwrap()
}

fn signed_event(content: &SetupPaymentFederationsContent, created_at: u64) -> Event {
    setup_payment_federations_event_builder(content)
        .unwrap()
        .custom_created_at(Timestamp::from_secs(created_at))
        .sign_with_keys(&test_keys())
        .unwrap()
}

fn signed_opaque_event(content: &str, created_at: u64) -> Event {
    nostr_sdk::EventBuilder::new(
        nostr_sdk::Kind::Custom(
            fedi_decentralized_nostr::setup_payment_federations::
                SETUP_PAYMENT_FEDERATIONS_EVENT_KIND,
        ),
        content,
    )
    .tag(nostr_sdk::Tag::identifier(
        fedi_decentralized_nostr::setup_payment_federations::SETUP_PAYMENT_FEDERATIONS_D_TAG,
    ))
    .custom_created_at(Timestamp::from_secs(created_at))
    .sign_with_keys(&test_keys())
    .unwrap()
}

fn test_relays() -> Vec<RelayUrl> {
    ["wss://one.example", "wss://two.example"]
        .into_iter()
        .map(|url| RelayUrl::parse(url).unwrap())
        .collect()
}

#[test]
fn complete_policy_fixture_pins_the_publisher_contract() {
    let temp = TempDir::new().unwrap();
    let path = write_policy(&temp, POLICY_FIXTURE);
    let content = read_content(&path).unwrap();
    assert_eq!(
        format!("{}\n", serde_json::to_string(&content).unwrap()),
        POLICY_FIXTURE
    );
}

#[test]
fn operator_template_cannot_reach_signing() {
    let temp = TempDir::new().unwrap();
    let path = write_policy(&temp, OPERATOR_TEMPLATE);
    assert!(read_content(&path).is_err());
}

#[test]
fn manifest_accepts_multiple_federations_through_the_shared_wire_type() {
    let content = content_with_invites(vec![public_invite(1), public_invite(2)]);
    setup_payment_federations_event_builder(&content)
        .expect("two distinct public federation invites are admitted");
}

#[test]
fn manifest_rejects_only_the_injected_unknown_field() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    assert!(
        serde_json::from_value::<SetupPaymentFederationsContent>(content.clone()).is_ok(),
        "base policy must be otherwise valid"
    );
    content["future_field"] = serde_json::json!(true);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    assert!(read_content(&path).is_err());
}

#[test]
fn manifest_keeps_the_guardian_transfer_v2_flag() {
    let temp = TempDir::new().unwrap();
    for enabled in [true, false] {
        let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
        content["guardian_transfer_v2"] = serde_json::json!(enabled);
        let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
        assert_eq!(
            read_content(&path)
                .unwrap()
                .legacy_features
                .guardian_transfer_v2,
            Some(enabled)
        );
    }
}

#[test]
fn manifest_keeps_fedis_minimum_fee() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    content["min_fedi_fee_ppm"] = serde_json::json!(100);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).unwrap();
    assert_eq!(read.min_fedi_fee_ppm, Some(100));
    validate_content_for_publication(&read, true).unwrap();

    // Above the lowest rate itself it could never be met.
    let refused = SetupPaymentFederationsContent {
        min_fedi_fee_ppm: Some(1_501),
        ..read
    };
    assert!(validate_content_for_publication(&refused, true).is_err());
}

#[test]
fn manifest_keeps_the_guardian_link_flag() {
    let temp = TempDir::new().unwrap();
    for enabled in [true, false] {
        let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
        content["guardian_link"] = serde_json::json!(enabled);
        let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
        assert_eq!(
            read_content(&path).unwrap().legacy_features.guardian_link,
            Some(enabled)
        );
    }
}

#[test]
fn manifest_keeps_the_badgeless_flag() {
    let temp = TempDir::new().unwrap();
    for enabled in [true, false] {
        let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
        content["badgeless_mg"] = serde_json::json!(enabled);
        let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
        assert_eq!(
            read_content(&path).unwrap().legacy_features.badgeless_mg,
            Some(enabled)
        );
    }
}

/// The fedimintd switches pass through the publisher unchanged, and an idle
/// round delay outside what fedimintd's session timeout allows is refused
/// rather than signed.
#[test]
fn manifest_keeps_the_fedimintd_switches() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    content["aleph_idle_round_delay_ms"] = serde_json::json!(250);
    content["iroh_legacy_timeouts"] = serde_json::json!(true);
    content["walletv2_legacy_vote_delay"] = serde_json::json!(false);
    content["p2p_sequential_frame_reads"] = serde_json::json!(true);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).expect("a policy with every switch is publishable");
    assert_eq!(read.legacy_features.aleph_idle_round_delay_ms, Some(250));
    assert_eq!(read.legacy_features.iroh_legacy_timeouts, Some(true));
    assert_eq!(read.legacy_features.walletv2_legacy_vote_delay, Some(false));
    assert_eq!(read.legacy_features.p2p_sequential_frame_reads, Some(true));
    setup_payment_federations_event_builder(&read).expect("the switches are admitted");

    content["aleph_idle_round_delay_ms"] = serde_json::json!(901);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).unwrap();
    assert!(setup_payment_federations_event_builder(&read).is_err());
}

#[test]
fn manifest_keeps_the_ecash_payouts_disabled_switch() {
    let temp = TempDir::new().unwrap();
    for disabled in [true, false] {
        let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
        content["ecash_payouts_disabled"] = serde_json::json!(disabled);
        let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
        let read = read_content(&path).unwrap();
        assert_eq!(read.legacy_features.ecash_payouts_disabled, Some(disabled));
        assert_eq!(
            serde_json::to_value(&read).unwrap()["ecash_payouts_disabled"],
            serde_json::json!(disabled),
            "the signed content carries the switch"
        );
    }
}

#[test]
fn manifest_keeps_the_uptime_history_wait() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    content["min_uptime_history_days"] = serde_json::json!(7);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).unwrap();
    assert_eq!(read.legacy_features.min_uptime_history_days, Some(7));
    assert_eq!(
        serde_json::to_value(&read).unwrap()["min_uptime_history_days"],
        serde_json::json!(7),
        "the signed content carries the wait"
    );
    content["min_uptime_history_days"] = serde_json::json!(31);
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).unwrap();
    assert!(
        setup_payment_federations_event_builder(&read).is_err(),
        "a wait over 30 days is refused before signing"
    );
}

/// A partial uptime minimum is published with the defaults filled in, while a
/// misspelled or future window is refused rather than signed as a default.
#[test]
fn manifest_checks_uptime_windows_it_would_otherwise_drop() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    content["min_uptime_percent"] = serde_json::json!({"7d": 85});
    let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
    let read = read_content(&path).expect("a partial minimum is publishable");
    assert_eq!(
        read.legacy_features.min_uptime_percent,
        Some(MinUptimePercent {
            day: 70,
            week: 85,
            month: 93
        })
    );

    for window in ["7D", "365d"] {
        content["min_uptime_percent"] = serde_json::json!({ window: 100 });
        let path = write_policy(&temp, &serde_json::to_string(&content).unwrap());
        let error = read_content(&path).expect_err("an unknown window is refused");
        assert!(
            error
                .to_string()
                .contains(&format!("min_uptime_percent.{window}")),
            "{error}"
        );
    }
}

#[test]
fn empty_stop_set_requires_explicit_acknowledgement() {
    let content = valid_content();
    assert!(validate_content_for_publication(&content, false).is_err());
    validate_content_for_publication(&content, true).unwrap();
    validate_content_for_publication(&content_with_invites(vec![public_invite(1)]), false).unwrap();
}

#[test]
fn signer_rejects_a_secret_for_another_publisher() {
    let result = sign_event(
        &valid_content(),
        Keys::generate().public_key(),
        Zeroizing::new(TEST_SECRET.to_owned()),
        Timestamp::from_secs(1_700_000_000),
    );
    assert!(result.is_err());
}

#[test]
fn signer_builds_an_event_that_self_admits() {
    let keys = test_keys();
    let event = sign_event(
        &valid_content(),
        keys.public_key(),
        Zeroizing::new(TEST_SECRET.to_owned()),
        Timestamp::from_secs(1_700_000_000),
    )
    .unwrap();
    admit_setup_payment_federations_event(
        &event,
        keys.public_key(),
        Timestamp::from_secs(1_700_000_000),
        None,
    )
    .unwrap();
}

#[test]
fn receipt_round_trip_preserves_the_exact_signed_event() {
    let temp = TempDir::new().unwrap();
    let event = signed_event(&valid_content(), 1_700_000_000);
    let receipt = temp.path().join("event.json");
    write_receipt(&receipt, &event).unwrap();
    assert_eq!(read_receipt(&receipt).unwrap(), event);
    assert!(write_receipt(&receipt, &event).is_err());
}

#[test]
fn receipt_reads_enforce_the_complete_event_bound() {
    let temp = TempDir::new().unwrap();
    let exact = temp.path().join("exact");
    let over = temp.path().join("over");
    std::fs::write(&exact, vec![b'x'; ROLE_FETCHED_EVENT_MAX_BYTES]).unwrap();
    std::fs::write(&over, vec![b'x'; ROLE_FETCHED_EVENT_MAX_BYTES + 1]).unwrap();
    assert_eq!(
        read_file_bounded(&exact, ROLE_FETCHED_EVENT_MAX_BYTES, "test")
            .unwrap()
            .len(),
        ROLE_FETCHED_EVENT_MAX_BYTES
    );
    assert!(read_file_bounded(&over, ROLE_FETCHED_EVENT_MAX_BYTES, "test").is_err());
}

#[test]
fn update_timestamp_always_outranks_the_previous_receipt() {
    let previous = signed_event(&valid_content(), 1_700_000_010);
    let admitted = restore_durably_admitted_setup_payment_federations_event(
        &previous,
        test_keys().public_key(),
    )
    .unwrap();
    assert_eq!(
        PublicationBasis::Previous(admitted)
            .next_timestamp(Timestamp::from_secs(1_700_000_000))
            .unwrap()
            .as_secs(),
        1_700_000_011
    );
}

#[test]
fn replacement_selection_is_order_independent_at_equal_timestamps() {
    let first = signed_event(&valid_content(), 1_700_000_000);
    let second = signed_event(&content_with_invites(vec![public_invite(1)]), 1_700_000_000);
    let expected = if first.id < second.id {
        first.id
    } else {
        second.id
    };
    for events in [
        vec![first.clone(), second.clone()],
        vec![second.clone(), first.clone()],
    ] {
        let latest = latest_address_state(&events, test_keys().public_key(), None).unwrap();
        assert_eq!(latest.event().id, expected);
    }
}

#[test]
fn previous_receipt_rejects_a_newer_relay_event() {
    let previous = signed_event(&valid_content(), 1_700_000_000);
    let newer = signed_event(&valid_content(), 1_700_000_001);
    let basis = PublicationBasis::Previous(
        restore_durably_admitted_setup_payment_federations_event(
            &previous,
            test_keys().public_key(),
        )
        .unwrap(),
    );
    assert!(
        basis
            .validate_relay_high_water(&[newer], test_keys().public_key())
            .is_err()
    );
}

#[test]
fn canonical_readback_rejects_a_newer_selected_event() {
    let published = signed_event(&valid_content(), 1_700_000_000);
    let newer = signed_event(&valid_content(), 1_700_000_001);
    assert!(verify_canonical_selection(&published, &[published.clone(), newer]).is_err());
}

#[test]
fn first_publication_rejects_a_latent_far_future_event() {
    let future = signed_event(&valid_content(), Timestamp::now().as_secs() + 86_401);
    assert!(
        PublicationBasis::First
            .validate_relay_high_water(&[future], test_keys().public_key())
            .is_err()
    );
}

#[test]
fn previous_receipt_rejects_a_latent_far_future_event() {
    let previous = signed_event(&valid_content(), 1_700_000_000);
    let future = signed_event(&valid_content(), Timestamp::now().as_secs() + 86_401);
    let basis = PublicationBasis::Previous(
        restore_durably_admitted_setup_payment_federations_event(
            &previous,
            test_keys().public_key(),
        )
        .unwrap(),
    );
    assert!(
        basis
            .validate_relay_high_water(&[future], test_keys().public_key())
            .is_err()
    );
}

#[test]
fn canonical_readback_rejects_a_latent_far_future_event() {
    let published = signed_event(&valid_content(), Timestamp::now().as_secs());
    let future = signed_event(&valid_content(), Timestamp::now().as_secs() + 86_401);
    assert!(verify_canonical_selection(&published, &[published.clone(), future]).is_err());
}

#[test]
fn newer_future_schema_event_is_an_opaque_high_water_mark() {
    let previous = signed_event(&valid_content(), 1_700_000_000);
    let future_schema =
        signed_opaque_event(r#"{"version":2,"new_required_field":true}"#, 1_700_000_001);
    let basis = PublicationBasis::Previous(
        restore_durably_admitted_setup_payment_federations_event(
            &previous,
            test_keys().public_key(),
        )
        .unwrap(),
    );
    assert!(
        PublicationBasis::First
            .validate_relay_high_water(&[future_schema.clone()], test_keys().public_key())
            .is_err()
    );
    assert!(
        basis
            .validate_relay_high_water(&[future_schema.clone()], test_keys().public_key())
            .is_err()
    );
    assert!(verify_canonical_selection(&previous, &[previous.clone(), future_schema]).is_err());
}

#[tokio::test]
async fn preflight_attempts_every_relay_after_incomplete_queries() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&attempts);
    let result = preflight_relays_with(
        &test_relays(),
        test_keys().public_key(),
        &PublicationBasis::First,
        move |relay, _| {
            let recorded = Arc::clone(&recorded);
            async move {
                recorded.lock().unwrap().push(relay);
                anyhow::bail!("incomplete relay answer")
            }
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!(attempts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn fanout_attempts_every_relay_and_reuses_the_exact_event() {
    let relays = test_relays();
    let event = signed_event(&valid_content(), 1_700_000_000);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&attempts);
    let first_relay = relays[0].clone();
    let result = publish_to_relays_with(&relays, &event, move |relay, candidate| {
        let recorded = Arc::clone(&recorded);
        let first_relay = first_relay.clone();
        async move {
            recorded.lock().unwrap().push(candidate.id);
            ensure!(relay != first_relay, "simulated relay failure");
            Ok(())
        }
    })
    .await;
    assert!(result.is_err());
    assert_eq!(attempts.lock().unwrap().as_slice(), &[event.id, event.id]);
}

#[tokio::test]
async fn receipt_is_written_before_the_first_network_attempt() {
    let temp = TempDir::new().unwrap();
    let receipt = temp.path().join("event.json");
    let event = signed_event(&valid_content(), 1_700_000_000);
    let checked = Arc::new(Mutex::new(false));
    let recorded = Arc::clone(&checked);
    let receipt_for_publish = receipt.clone();
    save_receipt_and_publish_with(
        &receipt,
        &test_relays()[..1],
        &event,
        move |_, candidate| {
            let recorded = Arc::clone(&recorded);
            let receipt = receipt_for_publish.clone();
            async move {
                assert_eq!(read_receipt(&receipt).unwrap(), candidate);
                *recorded.lock().unwrap() = true;
                Ok(())
            }
        },
    )
    .await
    .unwrap();
    assert!(*checked.lock().unwrap());
}

#[tokio::test]
async fn saved_event_can_be_republished_without_key_material() {
    let temp = TempDir::new().unwrap();
    let receipt = temp.path().join("event.json");
    let event = signed_event(&valid_content(), 1_700_000_000);
    write_receipt(&receipt, &event).unwrap();
    let restored = read_receipt(&receipt).unwrap();
    publish_to_relays_with(&test_relays()[..1], &restored, |_, _| async { Ok(()) })
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "opt-in leased local defe relay test; never contacts production"]
async fn publishes_and_verifies_on_a_leased_defe_relay() {
    if std::env::var(RUN_REAL_RELAY_TESTS_ENV).as_deref() != Ok("1") {
        return;
    }
    let relay = std::env::var("DEV_DEFE_NOSTR_RELAY_URL")
        .expect("run through defe-cli --request-relay=exclusive");
    let relay = RelayUrl::parse(&relay).unwrap();
    ensure_local_defe_relay(&relay).unwrap();
    let event = signed_event(&valid_content(), Timestamp::now().as_secs());
    publish_and_read_back(&relay, &event).await.unwrap();
}

#[test]
fn defe_relay_guard_requires_insecure_loopback() {
    ensure_local_defe_relay(&RelayUrl::parse("ws://127.0.0.1:7777").unwrap()).unwrap();
    ensure_local_defe_relay(&RelayUrl::parse("ws://[::1]:7777").unwrap()).unwrap();
    assert!(ensure_local_defe_relay(&RelayUrl::parse("wss://127.0.0.1:7777").unwrap()).is_err());
    assert!(ensure_local_defe_relay(&RelayUrl::parse("ws://10.0.0.1:7777").unwrap()).is_err());
    assert!(ensure_local_defe_relay(&RelayUrl::parse("wss://relay.example").unwrap()).is_err());
}

fn ensure_local_defe_relay(relay: &RelayUrl) -> anyhow::Result<()> {
    use nostr_sdk::nostr::types::url::Host;

    let url: &nostr_sdk::Url = relay.into();
    let loopback = match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(_)) | None => false,
    };
    ensure!(
        url.scheme() == "ws" && loopback,
        "defe integration test requires an insecure loopback relay"
    );
    Ok(())
}

fn content_with_rollout(rollout: serde_json::Value) -> SetupPaymentFederationsContent {
    let mut value: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    value["rollout"] = rollout;
    serde_json::from_value(value).unwrap()
}

fn previous_basis(content: &SetupPaymentFederationsContent) -> PublicationBasis {
    let previous = signed_event(content, 1_700_000_000);
    PublicationBasis::Previous(
        restore_durably_admitted_setup_payment_federations_event(
            &previous,
            test_keys().public_key(),
        )
        .unwrap(),
    )
}

#[test]
fn rollout_changes_must_start_from_the_previous_percentage() {
    let at = Timestamp::from_secs(1_700_001_000);
    let previous = previous_basis(&content_with_rollout(
        serde_json::json!({"a": [[1_700_000_000, 0], [1_700_002_000, 80]]}),
    ));
    // The previous ramp is at 40% at 1_700_001_000.
    let pause = content_with_rollout(serde_json::json!({"a": [[1_700_001_000, 40]]}));
    validate_rollout_continuity(&pause, &previous, at).unwrap();
    let revert =
        content_with_rollout(serde_json::json!({"a": [[1_700_000_990, 41], [1_700_002_800, 0]]}));
    validate_rollout_continuity(&revert, &previous, at).unwrap();

    for jump in [
        // Straight to off: 40 points at once.
        serde_json::json!({"a": [[1_700_001_000, 100], [1_700_002_000, 0]]}),
        // Held before its first point at 0, not at the previous 40%.
        serde_json::json!({"a": [[1_700_005_000, 0], [1_700_006_000, 100]]}),
        // A dropped feature is at 0%.
        serde_json::json!({}),
    ] {
        let error = validate_rollout_continuity(&content_with_rollout(jump.clone()), &previous, at)
            .expect_err("a jump needs acknowledgement");
        assert!(
            error.to_string().contains("a from 40.00%"),
            "{jump}: {error}"
        );
    }
}

#[test]
fn a_new_rollout_feature_starts_at_zero() {
    let at = Timestamp::from_secs(1_700_001_000);
    let previous = previous_basis(&valid_content());
    let ramp =
        content_with_rollout(serde_json::json!({"b": [[1_700_001_000, 0], [1_700_090_000, 10]]}));
    validate_rollout_continuity(&ramp, &previous, at).unwrap();
    validate_rollout_continuity(&ramp, &PublicationBasis::First, at).unwrap();
    let at_once = content_with_rollout(serde_json::json!({"b": [[1_700_001_000, 5]]}));
    assert!(validate_rollout_continuity(&at_once, &previous, at).is_err());
    assert!(validate_rollout_continuity(&at_once, &PublicationBasis::First, at).is_err());
    validate_rollout_continuity(&valid_content(), &previous, at).unwrap();
}

/// Every MG runs a published `seat_runtime` that no schedule limits, so
/// publishing one without a schedule is a jump to 100%, and a schedule for
/// it starts from there; a per-process runtime runs on no MG.
#[test]
fn seat_runtime_without_a_schedule_counts_as_every_mg() {
    let at = Timestamp::from_secs(1_700_001_000);
    let with = |fields: serde_json::Value| {
        let mut value: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value::<SetupPaymentFederationsContent>(value).unwrap()
    };
    let per_process = previous_basis(&valid_content());
    let everywhere = with(serde_json::json!({"seat_runtime": "single_process"}));
    let error = validate_rollout_continuity(&everywhere, &per_process, at)
        .expect_err("all MGs at once needs acknowledgement");
    assert!(
        error
            .to_string()
            .contains("seat_runtime from 0.00% to 100.00%"),
        "{error}"
    );
    let ramp = with(serde_json::json!({
        "seat_runtime": "single_process",
        "rollout": {"seat_runtime": [[1_700_001_000, 0], [1_700_090_000, 50]]},
    }));
    validate_rollout_continuity(&ramp, &per_process, at).unwrap();
    let previous_everywhere = previous_basis(&everywhere);
    assert!(validate_rollout_continuity(&ramp, &previous_everywhere, at).is_err());
    validate_rollout_continuity(&everywhere, &previous_everywhere, at).unwrap();
}

#[test]
fn manifest_keeps_rollout_schedules() {
    let temp = TempDir::new().unwrap();
    let mut content: serde_json::Value = serde_json::from_str(POLICY_FIXTURE).unwrap();
    content["rollout"] = serde_json::json!({"a": [[1, 0], [2, 100]]});
    let path = write_policy(&temp, &content.to_string());
    let parsed = read_content(&path).unwrap();
    assert_eq!(
        serde_json::to_value(parsed.legacy_features.rollout).unwrap(),
        serde_json::json!({"a": [[1, 0], [2, 100]]})
    );
}
