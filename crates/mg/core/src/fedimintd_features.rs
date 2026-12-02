//! Feature switches of the seats' fedimintd.
//!
//! The bundled fedimintd (fedibtc/fedimint fork) takes its [`Features`] in
//! two ways. At process start it reads the complete set from
//! [`FM_FEATURES_ENV`], which the seat process sets at spawn
//! ([`crate::seat_process`]). Once its consensus starts it reads further sets
//! over the driven control channel on its stdin, so a runtime switch changes
//! on a running child without a restart. A switch fixed at process start,
//! such as the iroh timeouts, takes a change when the child next starts.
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
//! - `iroh_legacy_timeouts`, fixed at process start: the child's iroh
//!   endpoints use fedimint 0.12's QUIC timeouts, 60s idle and 30s
//!   keep-alive, instead of 0.13's 5s and 1s. On unless the policy turns it
//!   off: the 1s keep-alive on every API connection costs a seat about
//!   5.7 MB/h each way, and clients on 0.13 still negotiate their own 5s idle
//!   timeout, since QUIC takes the smaller one. Without any policy, as in
//!   tests, it stays off.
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
