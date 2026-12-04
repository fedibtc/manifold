use fedimint_core::peer_availability::{
    PEER_AVAILABILITY_WINDOWS_SECS, PeerAvailability, WindowAvailability,
};

use super::*;

fn policy(seconds: u64, week: u8, month: u8) -> fedi_decentralized_domain::AdmittedFeaturePolicy {
    policy_with(serde_json::json!({
        "max_guardian_offline_secs": seconds, "min_uptime_percent": {"7d": week, "30d": month}
    }))
}

fn policy_with(fields: serde_json::Value) -> fedi_decentralized_domain::AdmittedFeaturePolicy {
    let mut content = serde_json::json!({
        "version": 1, "fman_version": "0.1.0", "federations": [],
        "telemetry_registration_url": "https://example.com/telemetry",
    });
    content
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
        serde_json::to_string(&content).unwrap().as_bytes(),
    )
    .unwrap()
    .features()
    .clone()
}

fn reports() -> GuardianReports {
    GuardianReports {
        federation_id: FederationId("test".into()),
        peers: (0..4).map(PeerId::from).collect(),
        disconnected: BTreeMap::new(),
        availability: BTreeMap::new(),
    }
}

/// A status answer from `reporter`, naming the given peers as disconnected.
fn status(reports: &mut GuardianReports, reporter: u16, disconnected: &[u16]) {
    reports.disconnected.insert(
        PeerId::from(reporter),
        disconnected.iter().copied().map(PeerId::from).collect(),
    );
}

fn availability(reports: &mut GuardianReports, reporter: u16, seen: u64, week: u16, month: u16) {
    reports.availability.insert(
        PeerId::from(reporter),
        PeerAvailability {
            last_seen_secs: BTreeMap::from([(PeerId::from(0), seen)]),
            windows: PEER_AVAILABILITY_WINDOWS_SECS
                .into_iter()
                .zip([week, month])
                .map(|(window_secs, score)| WindowAvailability {
                    window_secs,
                    coverage_bps: 10_000,
                    peers: BTreeMap::from([(PeerId::from(0), score)]),
                    ..Default::default()
                })
                .collect(),
        },
    );
}

/// What a reporter serves after resetting peer 0: no last-seen time, shared
/// coverage kept, and only what it saw since the reset for peer 0.
fn reset_availability(
    reports: &mut GuardianReports,
    reporter: u16,
    coverage: u16,
    score: Option<u16>,
) {
    let moved = PeerId::from(0);
    reports.availability.insert(
        PeerId::from(reporter),
        PeerAvailability {
            last_seen_secs: BTreeMap::new(),
            windows: PEER_AVAILABILITY_WINDOWS_SECS
                .into_iter()
                .map(|window_secs| WindowAvailability {
                    window_secs,
                    coverage_bps: 10_000,
                    peer_coverage_bps: BTreeMap::from([(moved, coverage)]),
                    peers: score.map(|score| (moved, score)).into_iter().collect(),
                })
                .collect(),
        },
    );
}

#[test]
fn eligibility_just_moved_guardian_needs_evidence_about_its_new_host() {
    let mut reports = reports();
    let policy = policy(3600, 90, 93);
    let moved = PeerId::from(0);

    // Status answers but every availability read failed. Nothing says the new
    // host is down, whatever the old host's contributions were.
    for reporter in [1, 2, 3] {
        status(&mut reports, reporter, &[]);
    }
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&moved]
            .reasons
            .is_empty()
    );

    // Availability answers too, with every reporter reset and nothing observed.
    for reporter in [1, 2, 3] {
        reset_availability(&mut reports, reporter, 0, None);
    }
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&moved]
            .reasons
            .is_empty()
    );

    // f reporters cannot call it down.
    status(&mut reports, 1, &[0]);
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&moved]
            .reasons
            .is_empty()
    );

    // f+1 can, at once and with or without availability.
    status(&mut reports, 2, &[0]);
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&moved].reasons,
        vec![ReplacementReason::Disconnected]
    );
    let availability = std::mem::take(&mut reports.availability);
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&moved].reasons,
        vec![ReplacementReason::Disconnected]
    );
    reports.availability = availability;

    // Fresh scores still qualify a connected new host that takes no part.
    for reporter in [1, 2] {
        status(&mut reports, reporter, &[]);
    }
    for reporter in [1, 2, 3] {
        reset_availability(&mut reports, reporter, 10, Some(0));
    }
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&moved].reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 0 },
            ReplacementReason::LowMonthScore { basis_points: 0 },
        ]
    );
}

#[test]
fn eligibility_healthy_replacement_overcomes_old_host_scores_without_changing_other_peers() {
    let mut reports = reports();
    let policy = policy(3600, 90, 93);
    let moved = PeerId::from(0);
    let other = PeerId::from(3);
    for reporter in [1, 2, 3] {
        availability(&mut reports, reporter, 9999, 2500, 2500);
        for window in &mut reports
            .availability
            .get_mut(&PeerId::from(reporter))
            .unwrap()
            .windows
        {
            window.peers.insert(other, 8000);
        }
    }
    let before = replacement_reasons(&reports, &policy, 10_000);
    assert_eq!(
        before[&moved].reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 2500 },
            ReplacementReason::LowMonthScore { basis_points: 2500 },
        ]
    );
    assert_eq!(
        before[&other].reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 8000 },
            ReplacementReason::LowMonthScore { basis_points: 8000 },
        ]
    );

    // Two observers have reset and seen a healthy successor. The third still
    // carries the old host's score; the other peer has not been reset.
    for reporter in [1, 2] {
        for window in &mut reports
            .availability
            .get_mut(&PeerId::from(reporter))
            .unwrap()
            .windows
        {
            window.peer_coverage_bps.insert(moved, 10);
            window.peers.insert(moved, 10_000);
        }
    }
    let after = replacement_reasons(&reports, &policy, 10_000);
    assert!(after[&moved].reasons.is_empty());
    assert_eq!(after[&other], before[&other]);
}

#[test]
fn eligibility_poor_uptime_after_reset_uses_fresh_coverage() {
    let mut reports = reports();
    let policy = policy(3600, 90, 93);
    let moved = PeerId::from(0);
    availability(&mut reports, 1, 9999, 8500, 9100);
    availability(&mut reports, 2, 9999, 8500, 9100);
    availability(&mut reports, 3, 9999, 10_000, 10_000);
    for window in &mut reports
        .availability
        .get_mut(&PeerId::from(2))
        .unwrap()
        .windows
    {
        window.coverage_bps = 100;
    }
    // Shared history differs: without the reset coverage, observer 2 is
    // excluded and the old host's healthy score masks the new host's failures.
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&moved]
            .reasons
            .is_empty()
    );
    for reporter in [1, 2] {
        for window in &mut reports
            .availability
            .get_mut(&PeerId::from(reporter))
            .unwrap()
            .windows
        {
            window.peer_coverage_bps.insert(moved, 10);
        }
    }
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&moved].reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 8500 },
            ReplacementReason::LowMonthScore { basis_points: 9100 },
        ]
    );
}

#[test]
fn eligibility_recent_timestamps_override_disconnection_and_scores_use_policy() {
    let mut reports = reports();
    for peer in [1, 2] {
        status(&mut reports, peer, &[0]);
        availability(&mut reports, peer, 9999, 8500, 9100);
    }
    assert_eq!(
        replacement_reasons(&reports, &policy(3600, 90, 93), 10_000)[&PeerId::from(0)].reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 8500 },
            ReplacementReason::LowMonthScore { basis_points: 9100 }
        ]
    );
    assert!(
        replacement_reasons(&reports, &policy(3600, 85, 91), 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
}

#[test]
fn eligibility_ignores_outsiders_and_needs_confirmed_absence() {
    let mut reports = reports();
    availability(&mut reports, 0, 1, 0, 0);
    availability(&mut reports, 1, 1, 10_000, 10_000);
    availability(&mut reports, 99, 1, 0, 0);
    assert!(
        replacement_reasons(&reports, &policy(3600, 90, 93), 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
    availability(&mut reports, 2, 6400, 10_000, 10_000);
    assert!(
        replacement_reasons(&reports, &policy(3600, 90, 93), 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
    availability(&mut reports, 2, 6399, 10_000, 10_000);
    assert_eq!(
        replacement_reasons(&reports, &policy(3600, 90, 93), 10_000)[&PeerId::from(0)].reasons,
        vec![ReplacementReason::Offline {
            last_seen_secs: 6399
        }]
    );
}

#[test]
fn eligibility_disconnection_fallback_requires_f_plus_one_other_members() {
    let mut reports = reports();
    reports.peers = (0..10).map(PeerId::from).collect();
    for reporter in [0, 1, 2, 3, 99] {
        status(&mut reports, reporter, &[0]);
    }
    let policy = policy(86_400, 90, 93);
    // Self and outsider reports cannot make three actual peers count as four.
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
    status(&mut reports, 4, &[]); // Answered, but not disconnected.
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
    status(&mut reports, 4, &[0]);
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&PeerId::from(0)].reasons,
        vec![ReplacementReason::Disconnected]
    );
}

#[test]
fn eligibility_recent_history_prevents_disconnection_fallback() {
    let mut reports = reports();
    let policy = policy(3600, 90, 93);
    for reporter in [1, 2] {
        status(&mut reports, reporter, &[0]);
    }
    assert_eq!(
        replacement_reasons(&reports, &policy, 10_000)[&PeerId::from(0)].reasons,
        vec![ReplacementReason::Disconnected]
    );
    for reporter in [1, 2] {
        availability(&mut reports, reporter, 9999, 10_000, 10_000);
    }
    assert!(
        replacement_reasons(&reports, &policy, 10_000)[&PeerId::from(0)]
            .reasons
            .is_empty()
    );
}

const DAY: u64 = 24 * 60 * 60;
const NOW: u64 = 100 * DAY;

/// Three peers report peer 0 last seen at `seen` with the given scores.
fn observed(seen: u64, week: u16, month: u16) -> GuardianReports {
    let mut reports = reports();
    for reporter in [1, 2, 3] {
        availability(&mut reports, reporter, seen, week, month);
    }
    reports
}

/// Advice for peer 0 under a flag that catches an hour's absence and any
/// score below 99%, so the advice thresholds alone decide.
fn advice(reports: &GuardianReports) -> (Vec<ReplacementReason>, ReplacementAdvice) {
    let assessment = replacement_reasons(reports, &policy(3600, 99, 99), NOW)
        .remove(&PeerId::from(0))
        .unwrap();
    (assessment.reasons.clone(), assessment.advice())
}

fn replace(reason: ReplacementReason) -> ReplacementAdvice {
    ReplacementAdvice::Replace { reason }
}

#[test]
fn advice_replaces_from_seven_days_offline_and_waits_before() {
    let just_under = NOW - 7 * DAY + 1;
    let (reasons, advice_) = advice(&observed(just_under, 10_000, 10_000));
    // Flagged, but only a few days down: wait.
    assert_eq!(
        reasons,
        vec![ReplacementReason::Offline {
            last_seen_secs: just_under
        }]
    );
    assert_eq!(advice_, ReplacementAdvice::Wait);
    let seven_days = NOW - 7 * DAY;
    assert_eq!(
        advice(&observed(seven_days, 10_000, 10_000)).1,
        replace(ReplacementReason::Offline {
            last_seen_secs: seven_days
        })
    );
}

#[test]
fn advice_replaces_below_sixty_percent_week_or_eighty_percent_month() {
    // Scores are basis points: 59.99% and 79.99% advise replacing, 60% and
    // 80% do not.
    assert_eq!(
        advice(&observed(NOW, 6000, 8000)).1,
        ReplacementAdvice::Wait
    );
    assert_eq!(
        advice(&observed(NOW, 5999, 8000)).1,
        replace(ReplacementReason::LowWeekScore { basis_points: 5999 })
    );
    assert_eq!(
        advice(&observed(NOW, 6000, 7999)).1,
        replace(ReplacementReason::LowMonthScore { basis_points: 7999 })
    );
    // Absence is the strongest evidence, then the week, then the month.
    assert_eq!(
        advice(&observed(NOW, 5000, 5000)).1,
        replace(ReplacementReason::LowWeekScore { basis_points: 5000 })
    );
    assert_eq!(
        advice(&observed(NOW - 8 * DAY, 5000, 5000)).1,
        replace(ReplacementReason::Offline {
            last_seen_secs: NOW - 8 * DAY
        })
    );
}

/// The advice uses its own thresholds, not the flag's: evidence below an
/// advice threshold advises replacing even when the flag was raised for
/// something else, and a flag on a score above the advice threshold waits.
#[test]
fn advice_thresholds_are_independent_of_the_flag() {
    let reports = observed(NOW - 8 * DAY, 9000, 7000);
    let lenient = replacement_reasons(&reports, &policy(30 * DAY, 50, 50), NOW)
        .remove(&PeerId::from(0))
        .unwrap();
    // Not flagged at all: no reasons, though the advice would say replace.
    assert!(lenient.reasons.is_empty());
    let strict_scores = replacement_reasons(&reports, &policy(30 * DAY, 95, 50), NOW)
        .remove(&PeerId::from(0))
        .unwrap();
    assert_eq!(
        strict_scores.reasons,
        vec![ReplacementReason::LowWeekScore { basis_points: 9000 }]
    );
    assert_eq!(
        strict_scores.advice(),
        replace(ReplacementReason::Offline {
            last_seen_secs: NOW - 8 * DAY
        })
    );
}

#[test]
fn advice_thresholds_come_from_the_policy() {
    let policy = policy_with(serde_json::json!({
        "max_guardian_offline_secs": 3600,
        "min_uptime_percent": {"7d": 99, "30d": 99},
        "replacement_advice": {"offline_secs": 2 * DAY, "7d": 95, "30d": 0},
    }));
    let advice = |reports: &GuardianReports| {
        replacement_reasons(reports, &policy, NOW)
            .remove(&PeerId::from(0))
            .unwrap()
            .advice()
    };
    assert_eq!(
        advice(&observed(NOW - 2 * DAY, 10_000, 10_000)),
        replace(ReplacementReason::Offline {
            last_seen_secs: NOW - 2 * DAY
        })
    );
    assert_eq!(
        advice(&observed(NOW, 9499, 10_000)),
        replace(ReplacementReason::LowWeekScore { basis_points: 9499 })
    );
    // 0 turns the month's advice off.
    assert_eq!(advice(&observed(NOW, 9500, 0)), ReplacementAdvice::Wait);
}

#[test]
fn advice_waits_on_disconnection_without_a_last_seen_time() {
    let mut reports = reports();
    for reporter in [1, 2] {
        status(&mut reports, reporter, &[0]);
    }
    assert_eq!(
        advice(&reports),
        (
            vec![ReplacementReason::Disconnected],
            ReplacementAdvice::Wait
        )
    );
}

#[test]
fn advice_replaces_a_revoked_holder_even_with_good_uptime() {
    let healthy = replacement_reasons(&observed(NOW, 10_000, 10_000), &policy(3600, 90, 93), NOW)
        .remove(&PeerId::from(0))
        .unwrap();
    assert!(healthy.reasons.is_empty());
    let revoked = healthy.revoked();
    assert_eq!(revoked.reasons, vec![ReplacementReason::HolderRevoked]);
    assert_eq!(revoked.advice(), replace(ReplacementReason::HolderRevoked));
    // Revocation outranks a long absence as the reason shown.
    let absent = replacement_reasons(&observed(NOW - 8 * DAY, 0, 0), &policy(3600, 90, 93), NOW)
        .remove(&PeerId::from(0))
        .unwrap()
        .revoked();
    assert_eq!(absent.advice(), replace(ReplacementReason::HolderRevoked));
}

/// Peer 0 scored `score` by reporters 1 to 3, which observed `coverages`
/// of both windows for it.
fn covered(coverages: [u16; 3], score: u16) -> GuardianReports {
    let mut reports = observed(NOW, score, score);
    for (reporter, coverage) in (1..=3).zip(coverages) {
        for window in &mut reports
            .availability
            .get_mut(&PeerId::from(reporter))
            .unwrap()
            .windows
        {
            window.coverage_bps = coverage;
        }
    }
    reports
}

#[test]
fn advice_waits_on_scores_from_too_little_observation() {
    // Just after a transfer resets the moved peer: it is flagged on its
    // fresh scores, but minutes of data do not advise replacing it.
    let mut reports = reports();
    for reporter in [1, 2, 3] {
        reset_availability(&mut reports, reporter, 10, Some(0));
    }
    let (reasons, advice_) = advice(&reports);
    assert_eq!(
        reasons,
        vec![
            ReplacementReason::LowWeekScore { basis_points: 0 },
            ReplacementReason::LowMonthScore { basis_points: 0 },
        ]
    );
    assert_eq!(advice_, ReplacementAdvice::Wait);

    // Both sides of the floor.
    assert_eq!(
        advice(&covered([2_499; 3], 5_000)).1,
        ReplacementAdvice::Wait
    );
    assert_eq!(
        advice(&covered([2_500; 3], 5_000)).1,
        replace(ReplacementReason::LowWeekScore {
            basis_points: 5_000
        })
    );
    // One reporter claiming full coverage cannot lift the f+1-th.
    assert_eq!(
        advice(&covered([10_000, 2_499, 2_499], 5_000)).1,
        ReplacementAdvice::Wait
    );
    assert_eq!(
        advice(&covered([10_000, 2_500, 100], 5_000)).1,
        replace(ReplacementReason::LowWeekScore {
            basis_points: 5_000
        })
    );
}
