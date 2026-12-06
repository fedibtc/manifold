//! Feature switches of the seats' fedimintd.
//!
//! The bundled fedimintd (fedibtc/fedimint fork) takes its [`Features`] in
//! two ways. At process start it reads the complete set from
//! [`FM_FEATURES_ENV`], which the seat process sets at spawn
//! ([`crate::seat_process`]). Once its consensus starts it reads further sets
//! over the driven control channel on its stdin, so a runtime switch changes
//! on a running child without a restart. A switch fixed at process start,
//! such as the iroh timeouts, needs a new child: a seat whose consensus runs
//! on a child started with other start-time switches restarts it after a
//! random delay ([`crate::seat_process::RespawnPolicy`]), so the guardians of
//! one federation, whose MGs all poll the same policy, do not restart
//! together. A change back before the restart cancels it. A child in a
//! ceremony is not restarted; it is once its consensus runs.
//!
//! The admitted feature policy decides the switches; no policy means all off
//! ([SPEC-setup-payment-federations](../../../../specs/SPEC-setup-payment-federations.md)).
//! The fleet derives them from the policy before its first seat starts and
//! republishes them on a watch that every seat loop follows. A seat starts
//! each child with the current set, sends it again when the child's consensus
//! starts, and again whenever it changes.
//!
//! - `aleph_idle_round_delay_ms`: while the child has nothing to order, it
//!   creates its AlephBFT unit only once this delay has passed since its last
//!   one, and its modules stop re-proposing votes their peers already
//!   recorded. It returns to the normal pace while it, or a peer, has items
//!   to order, and when it or a peer is about to shut down. An idle
//!   federation then exchanges a small fraction of the data it exchanges at
//!   the normal pace. `None` keeps the normal pace.
//! - `iroh_legacy_timeouts`, a kill switch fixed at process start: the
//!   child's iroh endpoints use fedimint 0.12's QUIC timeouts, 60s idle and
//!   30s keep-alive, instead of 0.13's 5s and 1s.
//! - `walletv2_legacy_vote_delay`, a kill switch: the child votes the
//!   walletv2 block count one block further behind its backend's tip, as
//!   fedimint 0.12 does.
//! - `p2p_sequential_frame_reads`, a kill switch: the child reads one p2p
//!   message from a peer at a time on its consensus connections, as fedimint
//!   did before it read them concurrently. Open connections switch before
//!   the next message they accept.
//!
//! Guardians with a switch on and guardians with it off agree on every
//! consensus outcome, so each MG may apply a change on its own schedule.

use fedi_decentralized_domain::AdmittedFeaturePolicy;
pub use fedimint_server::config::driven::{FM_FEATURES_ENV, Features};
use tokio::sync::watch;

/// Whether a child started with `started` lacks a start-time switch of
/// `current`. This is the one list of the switches a child reads only at
/// process start: it names every field, so a new switch does not compile
/// until it is classified here.
pub(crate) fn start_time_switches_differ(started: &Features, current: &Features) -> bool {
    let Features {
        aleph_idle_round_delay_ms: _,
        iroh_legacy_timeouts,
        walletv2_legacy_vote_delay: _,
        p2p_sequential_frame_reads: _,
    } = current;
    started.iroh_legacy_timeouts != *iroh_legacy_timeouts
}

/// The switches `policy` sets.
fn features(policy: Option<&AdmittedFeaturePolicy>) -> Features {
    Features {
        aleph_idle_round_delay_ms: policy
            .and_then(AdmittedFeaturePolicy::aleph_idle_round_delay_ms),
        iroh_legacy_timeouts: policy.is_some_and(AdmittedFeaturePolicy::iroh_legacy_timeouts),
        walletv2_legacy_vote_delay: policy
            .is_some_and(AdmittedFeaturePolicy::walletv2_legacy_vote_delay),
        p2p_sequential_frame_reads: policy
            .is_some_and(AdmittedFeaturePolicy::p2p_sequential_frame_reads),
    }
}

/// The switches `policy` sets now, republished as it changes. The returned
/// watch holds the current policy's switches before this returns, so a seat
/// started right after sees them.
pub(crate) fn follow_policy(
    mut policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
) -> watch::Sender<Features> {
    let switches = watch::Sender::new(features(policy.borrow_and_update().as_ref()));
    let follower = switches.clone();
    tokio::spawn(async move {
        while policy.changed().await.is_ok() {
            let next = features(policy.borrow_and_update().as_ref());
            follower.send_if_modified(|current| {
                let changed = *current != next;
                *current = next;
                changed
            });
        }
    });
    switches
}
