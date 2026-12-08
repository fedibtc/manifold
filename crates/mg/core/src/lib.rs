//! Manifold Guardian core: everything an MG *is*, with holes where the
//! capabilities it uses would be.
//!
//! Seats, the store, allocation, identity derivation, and guardian-fee
//! policy live here. The things an MG talks to — an ecash wallet
//! ([`wallet::EcashWallet`]), a fee vault
//! ([`guardian_fee::GuardianFeeVault`]), a backup sink
//! ([`backup::BackupSink`]) — are traits this crate defines and does not
//! implement, so adding a capability adds a dependency to the binary that
//! wires it, never to this crate.
//!
//! Module responsibilities, the concurrency model, and state ownership are
//! recorded in
//! [`ARCH-manifold-guardian`](../../specs/ARCH-manifold-guardian.md); the other records
//! under [`crates/mg/specs`](../../specs/) govern individual decisions and
//! behaviors (Linked Specs).

pub mod admin;
pub mod admin_http;
pub mod backup;
pub mod backup_worker;
pub mod bundled_fedimintd;
pub mod cpu_capacity;
pub mod db;
pub mod directory;
pub mod facts;
pub mod fedimint_api;
mod fedimint_stats;
pub mod fedimintd_features;
pub mod fleet;
pub mod guardian_fee;
pub mod guardian_link;
pub mod guardian_link_forward;
pub mod host_pressure;
pub mod identity;
pub mod legacy_layout;
#[cfg(target_os = "linux")]
pub mod nocow;
pub mod onboarding;
pub mod ordering_latency;
pub mod payout_wire;
pub mod push_callback;
pub mod remittance_metadata;
pub mod replacement_guardian;
pub mod restore;
pub mod rollout;
pub mod seat;
pub mod seat_capacity;
pub mod seat_process;
pub mod seat_readiness;
pub mod seat_runtime;
pub mod seat_store;
pub mod seats_host;
pub mod service;
pub mod transfer_native;
pub mod transfer_source;
pub mod transfer_state;
mod transfer_worker;
pub mod wallet;

#[cfg(test)]
#[path = "../tests/support/db.rs"]
pub(crate) mod test_support;
