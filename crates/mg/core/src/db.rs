mod guardian_link;
mod seat_grants;
mod seats;

pub(crate) use seat_grants::{SeatGrantRevocation, StoredSeatGrant, StoredSeatGrantState};

pub use guardian_link::{GuardianLinkDelivery, GuardianLinkRecord};
mod transfers;

pub(crate) use seats::SeatAdmissionResult;
pub(crate) use seats::SeatRecoveryFacts;
pub(crate) use seats::{CompletionCallbackOutcome, CompletionCallbackRecord};
pub use seats::{
    NewPayment, NewSeat, NewSeatGrant, PaymentRecord, RestoredGuardianConfig, RestoredSeat,
    SeatRecord,
};

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::wallet::Msats;
use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_service_manifold_guardian::{
    FederationId, MonthlyDataBudget, OfferEpoch, Plan,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Sqlite, SqlitePool, Transaction};
use thiserror::Error;

use crate::cpu_capacity::CpuCapacity;
use crate::host_pressure::{
    AverageWeights, PressureAverages, PressureSample, PressureState, PressureTotals,
    ResourceAverages,
};
use crate::identity::RootMnemonic;
use crate::ordering_latency::{OrderingLatencyAverage, OrderingLatencyState};
use crate::seat_capacity::SeatUnlockClock;
use crate::seat_readiness::{
    MeasuredUptime, UPTIME_SLOT_SECS, Uptime, UptimeHistory, UptimeOrigin, UptimeScores,
};
use fedi_decentralized_service_manifold_guardian::SeatId;

pub(crate) const IDENTITY_ID: i64 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnboardingStage {
    Identity,
    HolderAuthorization,
    InitialOffer,
    Complete,
}

/// Whether onboarding created this mnemonic or adopted it from a backup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WalletOrigin {
    Fresh,
    Restored,
}

impl WalletOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Restored => "restored",
        }
    }

    fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "fresh" => Ok(Self::Fresh),
            "restored" => Ok(Self::Restored),
            other => Err(DbError::CorruptRow {
                table: "identity",
                key: "1".to_owned(),
                detail: format!("unknown wallet origin {other:?}"),
            }),
        }
    }
}

impl OnboardingStage {
    fn parse(stage: &str) -> Result<Self, DbError> {
        match stage {
            "identity" => Ok(Self::Identity),
            "holder_authorization" => Ok(Self::HolderAuthorization),
            "initial_offer" => Ok(Self::InitialOffer),
            "complete" => Ok(Self::Complete),
            _ => Err(DbError::CorruptRow {
                table: "onboarding_state",
                key: "1".to_owned(),
                detail: format!("unknown stage {stage:?}"),
            }),
        }
    }
}

/// Quoting inputs, read and changed with their epoch. The price is the
/// operator's; the accepted payment federations are the membership of the
/// admitted common setup-payment set, written only by
/// [`Db::replace_setup_payment_policy`].
///
/// Storage is opinionated where the wire is general: the wire carries a list
/// of [`Plan`]s so the vocabulary can grow, but this daemon can serve exactly
/// one of them, so what it stores — and what an operator sets — is the price
/// it sells at, or nothing, meaning it is not selling.
/// [`QuoteSettings::plans`] states that price the way the wire does.
#[derive(Clone, PartialEq)]
pub(crate) struct QuoteSettings {
    pub(crate) price: Option<Msats>,
    pub(crate) payment_federations: Vec<FederationId>,
}

impl QuoteSettings {
    /// The offer as the wire states it: the stored price as the single plan
    /// this daemon serves, or an empty offer.
    pub(crate) fn plans(&self) -> Vec<Plan> {
        self.price
            .map(|price| Plan::InfiniteBestEffort {
                price_msats: price.0,
            })
            .into_iter()
            .collect()
    }
}

/// The column value for an operator's price: the
/// [payable price](locked_payments::denominations::payable_price_msats),
/// rounded up to what every payment federation can fund. Every setter
/// stores through this, and migration 0011 rounded prices stored before it,
/// so the stored price is the advertised and quoted price.
fn payable_price_column(price: Option<Msats>) -> Result<Option<i64>, DbError> {
    price
        .map(|Msats(price_msats)| {
            locked_payments::denominations::payable_price_msats(price_msats)
                .and_then(|payable| i64::try_from(payable).ok())
                .ok_or(DbError::PriceOutOfRange { price_msats })
        })
        .transpose()
}

#[derive(Clone)]
pub(crate) struct Offer {
    pub(crate) epoch: OfferEpoch,
    pub(crate) settings: QuoteSettings,
}

pub(crate) struct OfferSnapshot {
    pub(crate) offer: Offer,
    pub(crate) limits: SeatLimits,
    /// The CPU measurement the CPU limit divides; `None` before the first.
    pub(crate) cpu_capacity: Option<CpuCapacity>,
    /// Free slots under the lowest limit.
    pub(crate) slots: u32,
    /// The last readiness verdict, read with the epoch it was drawn with.
    pub(crate) ready_for_new_seats: bool,
}

#[derive(Clone, Debug)]
pub struct Db {
    pool: SqlitePool,
    /// Exclusive single-instance lock for this data root. Keeping it beside
    /// the pool makes every database holder retain the root through detached
    /// cleanup.
    _data_root_lock: Arc<std::fs::File>,
    /// Marked on every support-thread write, so a reader of the unread count
    /// (the guardian-link notifier) wakes instead of polling.
    support_changed: Arc<tokio::sync::watch::Sender<()>>,
}

impl Db {
    /// The durable generation for the one MG-wide telemetry capability.
    pub(crate) async fn telemetry_capability_generation(&self) -> Result<u64, DbError> {
        let generation: i64 =
            sqlx::query_scalar("SELECT generation FROM telemetry_capability WHERE id = 1")
                .fetch_one(&self.pool)
                .await?;
        u64::try_from(generation).map_err(|_| DbError::CorruptRow {
            table: "telemetry_capability",
            key: "1".to_owned(),
            detail: "generation is outside the u64 domain".into(),
        })
    }

    /// Rotate the global capability and return its new durable generation.
    pub(crate) async fn rotate_telemetry_capability_generation(&self) -> Result<u64, DbError> {
        let generation: Option<i64> = sqlx::query_scalar(
            "UPDATE telemetry_capability \
             SET generation = generation + 1, updated_at_ms = ? \
             WHERE id = 1 AND generation < 9223372036854775807 \
             RETURNING generation",
        )
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await?;
        let generation = generation.ok_or(DbError::TelemetryGenerationExhausted)?;
        u64::try_from(generation).map_err(|_| DbError::CorruptRow {
            table: "telemetry_capability",
            key: "1".to_owned(),
            detail: "generation is outside the u64 domain".into(),
        })
    }

    /// Read epoch, quote settings, and capacity in one SQLite snapshot.
    pub(crate) async fn offer_snapshot(
        &self,
        first_port_base: crate::facts::PortBase,
    ) -> Result<OfferSnapshot, DbError> {
        let mut tx = self.pool.begin().await?;
        let payment_rows: Vec<(String,)> = sqlx::query_as(
            "SELECT federation_id FROM setup_payment_federation_members ORDER BY federation_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let payment_federations = payment_rows
            .into_iter()
            .map(|(id,)| FederationId(id))
            .collect();
        let (epoch, price, ready_for_new_seats): (Vec<u8>, Option<i64>, bool) = sqlx::query_as(
            "SELECT offer_epoch, price_msats, ready_for_new_seats FROM offer_state WHERE id = 1",
        )
        .fetch_one(&mut *tx)
        .await?;
        let limits = SeatLimits::read(&mut tx).await?;
        let cpu_capacity = cpu_capacity_row(&mut tx).await?;
        let (active, next_no): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE d.quote_id IS NULL AND t.quote_id IS NULL), \
             COALESCE(MAX(s.seat_no) + 1, 0) \
             FROM seats s LEFT JOIN decommissioned_seats d USING (quote_id) \
             LEFT JOIN seat_transfer_out t USING (quote_id)",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let epoch = parse_offer_epoch(epoch)?;
        Ok(OfferSnapshot {
            offer: Offer {
                epoch,
                settings: QuoteSettings {
                    price: price.map(stored_price),
                    payment_federations,
                },
            },
            limits,
            cpu_capacity,
            slots: available_slots(limits.max_seats_total(), first_port_base, active, next_no),
            ready_for_new_seats,
        })
    }

    pub async fn open(data_root: &Path) -> Result<Self, DbError> {
        let data_root_lock = Arc::new(lock_data_root(data_root).await?);
        let path = data_root.join("fleet-manager.sqlite");
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            // REPLACE implements a uniqueness conflict as an implicit DELETE.
            // Make the schema's no-delete trigger cover that path on every
            // pooled connection as well as explicit DELETE statements.
            .pragma("recursive_triggers", "ON")
            .journal_mode(SqliteJournalMode::Wal)
            // FULL: commits fsync before returning. Rows here are promises
            // to external parties — signed commitments already sent to an
            // FA, and monotone counter updates that make refusals permanent —
            // and must survive power loss (ARCH-manifold-guardian-storage).
            // Unit tests lose no power, and their thousands of commits would
            // wait for a busy disk.
            .synchronous(if cfg!(test) {
                SqliteSynchronous::Off
            } else {
                SqliteSynchronous::Full
            })
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new().connect_with(options).await?;

        sqlx::migrate!("./migrations").run(&pool).await?;

        Ok(Self {
            pool,
            _data_root_lock: data_root_lock,
            support_changed: Arc::new(tokio::sync::watch::Sender::new(())),
        })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Begin a transaction at SQLite's single-writer linearization point.
    /// Deciding reads inside it therefore cannot race another offer writer.
    pub(super) async fn begin_write(&self) -> Result<Transaction<'static, Sqlite>, DbError> {
        Ok(self.pool.begin_with("BEGIN IMMEDIATE").await?)
    }

    /// Bind this data root to one Manifold environment, or confirm its existing
    /// binding. The insert is conflict-safe so concurrent first starts can only
    /// establish one winner; every other environment then fails before using
    /// any identity, policy, wallet, or seat state from this database.
    pub async fn bind_manifold_environment(
        &self,
        selected: ManifoldEnvironment,
    ) -> Result<(), DbError> {
        let selected_name = selected.to_string();
        sqlx::query(
            "INSERT INTO manifold_environment (id, environment) \
             SELECT 1, ? WHERE NOT EXISTS (SELECT 1 FROM manifold_environment)",
        )
        .bind(&selected_name)
        .execute(&self.pool)
        .await?;
        let bound: String =
            sqlx::query_scalar("SELECT environment FROM manifold_environment WHERE id = 1")
                .fetch_one(&self.pool)
                .await?;
        if bound != selected_name {
            return Err(DbError::ManifoldEnvironmentMismatch { bound, selected });
        }
        Ok(())
    }

    pub async fn load_identity(&self) -> Result<Option<RootMnemonic>, DbError> {
        Ok(
            sqlx::query!("SELECT mnemonic FROM identity WHERE id = ?", IDENTITY_ID)
                .fetch_optional(&self.pool)
                .await?
                .map(|row| RootMnemonic::parse(&row.mnemonic))
                .transpose()?,
        )
    }

    pub async fn onboarding_stage(&self) -> Result<OnboardingStage, DbError> {
        let stage: String = sqlx::query_scalar("SELECT stage FROM onboarding_state WHERE id = 1")
            .fetch_one(&self.pool)
            .await?;
        OnboardingStage::parse(&stage)
    }

    pub async fn wallet_origin(&self) -> Result<WalletOrigin, DbError> {
        let origin: String = sqlx::query_scalar("SELECT wallet_origin FROM identity WHERE id = 1")
            .fetch_one(&self.pool)
            .await?;
        WalletOrigin::parse(&origin)
    }

    /// Write the identity onboarding chose, once.
    ///
    /// A Manifold Guardian has exactly one mnemonic and acquires it exactly once,
    /// at onboarding: either freshly generated, or the phrase a restore
    /// recovered from ([`crate::onboarding`]). Nothing else creates one — a
    /// daemon that finds no identity row has not begun onboarding and does not
    /// invent one for itself, because a host that was going to be recovered
    /// would then be carrying a mnemonic nobody asked for.
    ///
    /// A second call fails on the primary key, which is the enforcement of
    /// "onboarding happens once".
    pub async fn install_identity(&self, identity: &RootMnemonic) -> Result<(), DbError> {
        let phrase = identity.phrase();
        let created_at_ms = now_ms();
        let mut tx = self.begin_write().await?;
        let stage: String = sqlx::query_scalar("SELECT stage FROM onboarding_state WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
        let stage = OnboardingStage::parse(&stage)?;
        if stage != OnboardingStage::Identity {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::Identity,
                actual: stage,
            });
        }
        sqlx::query(
            "INSERT INTO identity (id, mnemonic, wallet_origin, created_at_ms) VALUES (?, ?, ?, ?)",
        )
        .bind(IDENTITY_ID)
        .bind(phrase)
        .bind(WalletOrigin::Fresh.as_str())
        .bind(created_at_ms)
        .execute(&mut *tx)
        .await?;
        let stage_update = sqlx::query(
            "UPDATE onboarding_state SET stage = 'holder_authorization', updated_at_ms = ? \
             WHERE id = 1 AND stage = 'identity'",
        )
        .bind(created_at_ms)
        .execute(&mut *tx)
        .await?;
        if stage_update.rows_affected() != 1 {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::Identity,
                actual: stage,
            });
        }
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn payout_destination(&self) -> Result<Option<String>, DbError> {
        Ok(
            sqlx::query_scalar("SELECT destination FROM payout_settings WHERE id = 1")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub(crate) async fn set_payout_destination(
        &self,
        destination: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query("UPDATE payout_settings SET destination = ? WHERE id = 1")
            .bind(destination)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Replace the whole offer (the offer is one fact). A changed offer draws
    /// a fresh epoch, permanently refusing every quote priced under the old
    /// one; an unchanged offer keeps the epoch, so a redundant set does not
    /// invalidate quotes in flight.
    pub(crate) async fn set_offered_price(
        &self,
        price: Option<Msats>,
    ) -> Result<OfferEpoch, DbError> {
        let price_msats = payable_price_column(price)?;
        let updated_at_ms = now_ms();
        let mut tx = self.begin_write().await?;
        let existing = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT price_msats FROM offer_state WHERE id = 1",
        )
        .fetch_one(&mut *tx)
        .await?;
        if existing != price_msats {
            // A CSPRNG draw prevents a refused epoch from recurring after a
            // restore; do not replace it with a derived or sequential value.
            sqlx::query(
                "UPDATE offer_state SET price_msats = ?, updated_at_ms = ?, offer_epoch = ? \
                 WHERE id = 1",
            )
            .bind(price_msats)
            .bind(updated_at_ms)
            .bind(fresh_offer_epoch().as_bytes().as_slice())
            .execute(&mut *tx)
            .await?;
        }
        let epoch =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT offer_epoch FROM offer_state WHERE id = 1")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        parse_offer_epoch(epoch)
    }

    /// Store the first complete operator offer and finish setup. The
    /// Holder-authorization stage has already been settled, by a retained
    /// authorization or the operator's skip.
    /// Returns the stored (payable) price.
    pub async fn configure_initial_offer(
        &self,
        price: Option<Msats>,
        max_seats: Option<u32>,
        monthly_data_budget: MonthlyDataBudget,
    ) -> Result<Option<Msats>, DbError> {
        let price_msats = payable_price_column(price)?;
        let updated_at_ms = now_ms();
        let mut tx = self.begin_write().await?;
        let stage: String = sqlx::query_scalar("SELECT stage FROM onboarding_state WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
        if OnboardingStage::parse(&stage)? != OnboardingStage::InitialOffer {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::InitialOffer,
                actual: OnboardingStage::parse(&stage)?,
            });
        }
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seats s LEFT JOIN decommissioned_seats d USING (quote_id) \
             LEFT JOIN seat_transfer_out t USING (quote_id) \
             WHERE d.quote_id IS NULL AND t.quote_id IS NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        let active = u32::try_from(active).unwrap_or(u32::MAX);
        if let Some(requested) = max_seats.filter(|requested| *requested < active) {
            return Err(DbError::SeatLimitBelowActive { requested, active });
        }
        sqlx::query(
            "UPDATE offer_state SET price_msats = ?, max_seats = ?, monthly_data_budget = ?, \
             updated_at_ms = ?, offer_epoch = ? WHERE id = 1",
        )
        .bind(price_msats)
        .bind(max_seats.map(i64::from))
        .bind(monthly_data_budget.to_string())
        .bind(updated_at_ms)
        .bind(fresh_offer_epoch().as_bytes().as_slice())
        .execute(&mut *tx)
        .await?;
        let stage_update = sqlx::query(
            "UPDATE onboarding_state SET stage = 'complete', updated_at_ms = ? WHERE id = 1",
        )
        .bind(updated_at_ms)
        .execute(&mut *tx)
        .await?;
        if stage_update.rows_affected() != 1 {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::InitialOffer,
                actual: OnboardingStage::parse(&stage)?,
            });
        }
        tx.commit().await?;
        Ok(price_msats.map(stored_price))
    }

    pub(crate) async fn max_seats(&self) -> Result<Option<u32>, DbError> {
        let max_seats: Option<i64> =
            sqlx::query_scalar("SELECT max_seats FROM offer_state WHERE id = 1")
                .fetch_one(&self.pool)
                .await?;
        max_seats.map(stored_max_seats).transpose()
    }

    pub async fn active_seat_count(&self) -> Result<u32, DbError> {
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seats s LEFT JOIN decommissioned_seats d USING (quote_id) \
             LEFT JOIN seat_transfer_out t USING (quote_id) \
             WHERE d.quote_id IS NULL AND t.quote_id IS NULL",
        )
        .fetch_one(&self.pool)
        .await?;
        u32::try_from(active).map_err(|_| DbError::CorruptRow {
            table: "seats",
            key: "active-count".to_owned(),
            detail: "active seat count is outside the u32 domain".to_owned(),
        })
    }

    /// Apply one change to what limits admission, in one write transaction.
    ///
    /// The operator's `max_seats` may not fall below the active seat count. A
    /// runtime limit may; it then only leaves zero free slots.
    ///
    /// The offer epoch is replaced in the same transaction when an operator
    /// limit (`max_seats` or the monthly data budget) or the readiness verdict
    /// changes, and when the change takes
    /// the last free slot away, as the admission of the last slot does. So a
    /// current-epoch quote always has a slot (SPEC-quote-settlement). A runtime
    /// limit change that leaves a free slot keeps the epoch: outstanding quotes
    /// still compete for the remaining slots. Returns whether a stored value
    /// changed.
    pub(crate) async fn update_seats_config(
        &self,
        update: SeatsConfigUpdate,
        first_port_base: crate::facts::PortBase,
    ) -> Result<bool, DbError> {
        let mut tx = self.begin_write().await?;
        let ready: bool =
            sqlx::query_scalar("SELECT ready_for_new_seats FROM offer_state WHERE id = 1")
                .fetch_one(&mut *tx)
                .await?;
        let before = SeatsConfig {
            limits: SeatLimits::read(&mut tx).await?,
            ready_for_new_seats: ready,
        };
        let after = before.with(update);
        let (active, next_no): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE d.quote_id IS NULL AND t.quote_id IS NULL), \
             COALESCE(MAX(s.seat_no) + 1, 0) \
             FROM seats s LEFT JOIN decommissioned_seats d USING (quote_id) \
             LEFT JOIN seat_transfer_out t USING (quote_id)",
        )
        .fetch_one(&mut *tx)
        .await?;
        if let Some(Some(requested)) = update.max_seats {
            let active = u32::try_from(active).unwrap_or(u32::MAX);
            if requested < active {
                return Err(DbError::SeatLimitBelowActive { requested, active });
            }
        }
        if after == before {
            tx.commit().await?;
            return Ok(false);
        }
        let slots = |config: &SeatsConfig| {
            available_slots(
                config.limits.max_seats_total(),
                first_port_base,
                active,
                next_no,
            )
        };
        // The operator's limits at the figure in force before the write, so a
        // published-figure change falls under the runtime rule below.
        let per_seat = before.limits.policy_seat_monthly_data_gb;
        let operator_changed = after.limits.operator(per_seat) != before.limits.operator(per_seat);
        let rotate = operator_changed
            || after.ready_for_new_seats != before.ready_for_new_seats
            || (slots(&before) > 0 && slots(&after) == 0);
        let limits = after.limits;
        sqlx::query(
            "UPDATE offer_state SET max_seats = ?, memory_max_seats = ?, policy_max_seats = ?, \
             cpu_max_seats = ?, disk_max_seats = ?, unlock_max_seats = ?, \
             monthly_data_budget = ?, policy_seat_monthly_data_gb = ?, \
             ready_for_new_seats = ? WHERE id = 1",
        )
        .bind(limits.max_seats.map(i64::from))
        .bind(i64::from(limits.memory_max_seats))
        .bind(i64::from(limits.policy_max_seats))
        .bind(limits.cpu_max_seats.map(i64::from))
        .bind(limits.disk_max_seats.map(i64::from))
        .bind(i64::from(limits.unlock_max_seats))
        .bind(limits.monthly_data_budget.to_string())
        .bind(i64::from(limits.policy_seat_monthly_data_gb.get()))
        .bind(after.ready_for_new_seats)
        .execute(&mut *tx)
        .await?;
        if operator_changed {
            sqlx::query("UPDATE offer_state SET updated_at_ms = ? WHERE id = 1")
                .bind(now_ms())
                .execute(&mut *tx)
                .await?;
        }
        if rotate {
            // A CSPRNG draw prevents a refused epoch from recurring after a
            // restore; do not replace it with a derived or sequential value.
            sqlx::query("UPDATE offer_state SET offer_epoch = ? WHERE id = 1")
                .bind(fresh_offer_epoch().as_bytes().as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) async fn complete_onboarding_for_test(
        &self,
        max_seats: Option<u32>,
    ) -> Result<(), DbError> {
        let mut tx = self.begin_write().await?;
        sqlx::query("UPDATE offer_state SET max_seats = ?, updated_at_ms = ? WHERE id = 1")
            .bind(max_seats.map(i64::from))
            .bind(now_ms())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE onboarding_state SET stage = 'complete', updated_at_ms = ? WHERE id = 1",
        )
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Load the complete signed feature event for revalidation on restart.
    pub async fn feature_config_json(&self, publisher: &str) -> Result<Option<String>, DbError> {
        Ok(
            sqlx::query_scalar(
                "SELECT event_json FROM nostr_feature_config_v1 WHERE publisher = ?",
            )
            .bind(publisher)
            .fetch_optional(&self.pool)
            .await?,
        )
    }

    /// Replace the feature cache without touching payment state or the offer epoch.
    pub async fn store_feature_config(&self, publisher: &str, event: &str) -> Result<(), DbError> {
        sqlx::query("INSERT INTO nostr_feature_config_v1 (publisher, event_json) VALUES (?, ?) ON CONFLICT (publisher) DO UPDATE SET event_json = excluded.event_json").bind(publisher).bind(event).execute(&self.pool).await?;
        Ok(())
    }

    /// The retained common setup-payment publication (the complete Nostr
    /// event), or `None` before the first admission. The Nostr boundary
    /// statically revalidates it after restart and uses it as the NIP-01
    /// high-water mark.
    pub(crate) async fn setup_payment_event_json(&self) -> Result<Option<String>, DbError> {
        Ok(
            sqlx::query!("SELECT event_json FROM nostr_setup_payment_federations WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?
                .map(|row| row.event_json),
        )
    }

    /// Load the retained Holder-authorization event, first removing one whose
    /// issue time lies beyond the receiver bound. The Nostr boundary
    /// revalidates the returned event.
    pub(crate) async fn holder_authorization_event_json(
        &self,
        max_issued_at: u64,
    ) -> Result<Option<String>, DbError> {
        let mut tx = self.begin_write().await?;
        sqlx::query("DELETE FROM holder_authorization WHERE authorization_issued_at > ?")
            .bind(max_issued_at.to_be_bytes().to_vec())
            .execute(&mut *tx)
            .await?;
        let event = sqlx::query_scalar("SELECT event_json FROM holder_authorization WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(event)
    }

    /// Retain a verified Holder authorization as this MG's only one when its
    /// signed issue time is later than the retained one's. An equal or older
    /// statement cannot roll the retained authorization back.
    pub(crate) async fn replace_holder_authorization_event(
        &self,
        authorization_issued_at: u64,
        event_json: &str,
        max_issued_at: u64,
    ) -> Result<(), DbError> {
        if authorization_issued_at > max_issued_at {
            return Err(DbError::HolderAuthorizationIssuedAtTooFarFuture);
        }
        let mut tx = self.begin_write().await?;
        sqlx::query("DELETE FROM holder_authorization WHERE authorization_issued_at > ?")
            .bind(max_issued_at.to_be_bytes().to_vec())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO holder_authorization (id, authorization_issued_at, event_json) \
             VALUES (1, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET \
             authorization_issued_at = excluded.authorization_issued_at, \
             event_json = excluded.event_json \
             WHERE excluded.authorization_issued_at > holder_authorization.authorization_issued_at",
        )
        .bind(authorization_issued_at.to_be_bytes().to_vec())
        .bind(event_json)
        .execute(&mut *tx)
        .await?;
        let stage: String = sqlx::query_scalar("SELECT stage FROM onboarding_state WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
        let stage = OnboardingStage::parse(&stage)?;
        let stage_update = sqlx::query(
            "UPDATE onboarding_state SET stage = 'initial_offer', updated_at_ms = ? \
             WHERE id = 1 AND stage = 'holder_authorization'",
        )
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        if stage == OnboardingStage::HolderAuthorization && stage_update.rows_affected() != 1 {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::HolderAuthorization,
                actual: stage,
            });
        }
        tx.commit().await?;
        Ok(())
    }

    /// Settle the Holder-authorization stage without an authorization: the
    /// operator runs this MG without a badge. Nothing records the skip; an MG
    /// is badgeless exactly while no authorization is retained, so a later
    /// enrollment needs no second fact changed.
    pub async fn skip_holder_authorization(&self) -> Result<(), DbError> {
        let mut tx = self.begin_write().await?;
        let stage: String = sqlx::query_scalar("SELECT stage FROM onboarding_state WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
        let stage = OnboardingStage::parse(&stage)?;
        if stage != OnboardingStage::HolderAuthorization {
            return Err(DbError::WrongOnboardingStage {
                expected: OnboardingStage::HolderAuthorization,
                actual: stage,
            });
        }
        sqlx::query(
            "UPDATE onboarding_state SET stage = 'initial_offer', updated_at_ms = ? WHERE id = 1",
        )
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Atomically replace the setup-payment policy: retain the admitted
    /// event, replace the derived accepted membership, and — when any
    /// previously accepted member is no longer in the set — draw a fresh
    /// offer epoch, all in one transaction. Every outstanding quote against
    /// a removed federation is thereby refused (with its refund) rather than
    /// settled; additions leave in-flight quotes valid.
    pub(crate) async fn replace_setup_payment_policy(
        &self,
        event_json: &str,
        member_ids: &[FederationId],
    ) -> Result<(), DbError> {
        let mut tx = self.begin_write().await?;
        let previous: Vec<String> =
            sqlx::query_scalar("SELECT federation_id FROM setup_payment_federation_members")
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query!(
            "INSERT INTO nostr_setup_payment_federations (id, event_json) VALUES (1, ?) \
             ON CONFLICT (id) DO UPDATE SET event_json = excluded.event_json",
            event_json,
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM setup_payment_federation_members")
            .execute(&mut *tx)
            .await?;
        for member in member_ids {
            sqlx::query("INSERT INTO setup_payment_federation_members (federation_id) VALUES (?)")
                .bind(&member.0)
                .execute(&mut *tx)
                .await?;
        }
        let removed_any = previous
            .iter()
            .any(|previous_id| !member_ids.iter().any(|member| member.0 == *previous_id));
        if removed_any {
            sqlx::query("UPDATE offer_state SET offer_epoch = ? WHERE id = 1")
                .bind(fresh_offer_epoch().as_bytes().as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Record one uptime slot under a required history of
    /// `min_history_days` and return the updated history, or `None` while no
    /// slot has been up.
    pub(crate) async fn record_uptime_slot(
        &self,
        slot: u64,
        up: bool,
        min_history_days: u32,
    ) -> Result<Option<Uptime>, DbError> {
        let mut tx = self.begin_write().await?;
        let previous = uptime_row(&mut tx).await?;
        let next = Uptime::record(previous, slot, up, min_history_days);
        if let Some(next) = next
            && Some(next) != previous
        {
            let (history, measured) = match next.history {
                UptimeHistory::UpgradePending { .. } => ("upgrade_pending", None),
                UptimeHistory::Measuring(measured) => (
                    match measured.origin {
                        UptimeOrigin::FirstUpSlot => "since_first_up_slot",
                        UptimeOrigin::Upgrade { .. } => "since_upgrade",
                    },
                    Some(measured),
                ),
            };
            let int = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
            let recent = measured.map_or(UptimeScores::ZERO, |measured| measured.recent);
            sqlx::query(
                "INSERT INTO uptime (id, day, week, month, slot, history, measured_since_slot, \
                 measured_up_slots, measured_day, measured_week, measured_month, proven_days) \
                 VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (id) DO UPDATE SET day = excluded.day, week = excluded.week, \
                 month = excluded.month, slot = excluded.slot, history = excluded.history, \
                 measured_since_slot = excluded.measured_since_slot, \
                 measured_up_slots = excluded.measured_up_slots, \
                 measured_day = excluded.measured_day, measured_week = excluded.measured_week, \
                 measured_month = excluded.measured_month, proven_days = excluded.proven_days",
            )
            .bind(next.scores.day)
            .bind(next.scores.week)
            .bind(next.scores.month)
            .bind(int(next.slot))
            .bind(history)
            .bind(measured.map(|measured| int(measured.since)))
            .bind(int(measured.map_or(0, |measured| measured.up_slots)))
            .bind(recent.day)
            .bind(recent.week)
            .bind(recent.month)
            .bind(i64::from(
                measured.map_or(0, |measured| measured.proven_days),
            ))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(next)
    }

    /// When this MG started unlocking seats, and with how many.
    pub(crate) async fn seat_unlock_clock(&self) -> Result<SeatUnlockClock, DbError> {
        let (started_at_ms, base_seats): (i64, i64) = sqlx::query_as(
            "SELECT seat_unlock_started_at_ms, seat_unlock_base_seats FROM offer_state WHERE id = 1",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(SeatUnlockClock {
            started_at: from_millis(started_at_ms),
            base_seats: stored_max_seats(base_seats)?,
        })
    }

    /// Start the unlock clock again at `started_at`, with the seats it
    /// started with.
    pub(crate) async fn restart_seat_unlock_clock(
        &self,
        started_at: SystemTime,
    ) -> Result<(), DbError> {
        let millis = started_at.duration_since(UNIX_EPOCH).map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
        sqlx::query("UPDATE offer_state SET seat_unlock_started_at_ms = ? WHERE id = 1")
            .bind(millis)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The stored CPU measurement, or `None` before the first.
    pub(crate) async fn cpu_capacity(&self) -> Result<Option<CpuCapacity>, DbError> {
        let mut conn = self.pool.acquire().await?;
        cpu_capacity_row(&mut conn).await
    }

    /// Replace the stored CPU measurement.
    pub(crate) async fn record_cpu_capacity(&self, capacity: &CpuCapacity) -> Result<(), DbError> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO cpu_capacity (id, benchmark_version, cpu_count, cpu_model, \
             iterations_per_sec, single_core_iterations_per_sec, measured_at_ms) \
             VALUES (1, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET benchmark_version = excluded.benchmark_version, \
             cpu_count = excluded.cpu_count, \
             cpu_model = excluded.cpu_model, iterations_per_sec = excluded.iterations_per_sec, \
             single_core_iterations_per_sec = excluded.single_core_iterations_per_sec, \
             measured_at_ms = excluded.measured_at_ms",
        )
        .bind(i64::from(capacity.benchmark_version))
        .bind(i64::from(capacity.cpu_count.get()))
        .bind(&capacity.cpu_model)
        .bind(i64::from(capacity.iterations_per_sec))
        .bind(i64::from(capacity.single_core_iterations_per_sec))
        .bind(now_ms())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// This MG's rollout seed: the stored one, or `fresh` stored now when
    /// there is none yet. One write transaction, so concurrent first calls
    /// agree on one seed.
    pub(crate) async fn rollout_seed(&self, fresh: [u8; 32]) -> Result<[u8; 32], DbError> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO rollout_seed (id, seed) VALUES (1, ?) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&fresh[..])
        .execute(&mut *tx)
        .await?;
        let seed: Vec<u8> = sqlx::query_scalar("SELECT seed FROM rollout_seed WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(seed
            .try_into()
            .expect("the seed is 32 bytes by schema CHECK"))
    }

    /// The uptime history, or `None` before the first up slot.
    pub(crate) async fn uptime(&self) -> Result<Option<Uptime>, DbError> {
        let mut conn = self.pool.acquire().await?;
        uptime_row(&mut conn).await
    }

    /// Account for this run's pressure `reading`, `None` when the counters
    /// could not be read ([`PressureState::record`]), and return the history
    /// after it, or `None` before the first reading.
    pub(crate) async fn record_host_pressure(
        &self,
        reading: Option<PressureSample>,
    ) -> Result<Option<PressureState>, DbError> {
        let mut tx = self.begin_write().await?;
        let previous = host_pressure_row(&mut tx).await?;
        let Some(reading) = reading else {
            return Ok(previous);
        };
        let next = PressureState::record(previous, reading);
        let millis = i64::try_from(
            next.last
                .at
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let averages = next.averages;
        sqlx::query(
            "INSERT INTO host_pressure \
             (id, sampled_at_ms, cpu_some_us, io_some_us, memory_some_us, cpu_6h, cpu_3_5d, \
             io_6h, io_3_5d, memory_6h, memory_3_5d, weight_6h, weight_3_5d) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET sampled_at_ms = excluded.sampled_at_ms, \
             cpu_some_us = excluded.cpu_some_us, io_some_us = excluded.io_some_us, \
             memory_some_us = excluded.memory_some_us, \
             cpu_6h = excluded.cpu_6h, cpu_3_5d = excluded.cpu_3_5d, \
             io_6h = excluded.io_6h, io_3_5d = excluded.io_3_5d, \
             memory_6h = excluded.memory_6h, memory_3_5d = excluded.memory_3_5d, \
             weight_6h = excluded.weight_6h, weight_3_5d = excluded.weight_3_5d",
        )
        .bind(millis)
        .bind(i64::try_from(next.last.totals.cpu_us).unwrap_or(i64::MAX))
        .bind(i64::try_from(next.last.totals.io_us).unwrap_or(i64::MAX))
        .bind(i64::try_from(next.last.totals.memory_us).unwrap_or(i64::MAX))
        .bind(averages.map(|averages| averages.cpu.six_hours))
        .bind(averages.map(|averages| averages.cpu.three_and_a_half_days))
        .bind(averages.map(|averages| averages.io.six_hours))
        .bind(averages.map(|averages| averages.io.three_and_a_half_days))
        .bind(averages.map(|averages| averages.memory.six_hours))
        .bind(averages.map(|averages| averages.memory.three_and_a_half_days))
        .bind(averages.map(|averages| averages.weights.six_hours))
        .bind(averages.map(|averages| averages.weights.three_and_a_half_days))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(next))
    }

    /// Account for a run that read its running seats at `at`, with the median
    /// of their interval means ([`OrderingLatencyState::record`]), and return
    /// the history after it.
    pub(crate) async fn record_ordering_latency(
        &self,
        at: SystemTime,
        median_secs: Option<f64>,
    ) -> Result<OrderingLatencyState, DbError> {
        let mut tx = self.begin_write().await?;
        let row: Option<(i64, Option<f64>, Option<f64>)> = sqlx::query_as(
            "SELECT sampled_at_ms, average_6h_secs, weight_6h FROM ordering_latency WHERE id = 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let previous = row.map(|(at, average, weight)| OrderingLatencyState {
            sampled_at: from_millis(at),
            average: match (average, weight) {
                (Some(six_hours_secs), Some(weight)) => Some(OrderingLatencyAverage {
                    six_hours_secs,
                    weight,
                }),
                (None, None) => None,
                _ => unreachable!("average and weight or neither by schema CHECK"),
            },
        });
        let next = OrderingLatencyState::record(previous, at, median_secs);
        let millis = i64::try_from(
            next.sampled_at
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        sqlx::query(
            "INSERT INTO ordering_latency (id, sampled_at_ms, average_6h_secs, weight_6h) \
             VALUES (1, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET sampled_at_ms = excluded.sampled_at_ms, \
             average_6h_secs = excluded.average_6h_secs, weight_6h = excluded.weight_6h",
        )
        .bind(millis)
        .bind(next.average.map(|average| average.six_hours_secs))
        .bind(next.average.map(|average| average.weight))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(next)
    }

    pub async fn offer_epoch(&self) -> Result<OfferEpoch, DbError> {
        let (epoch,): (Vec<u8>,) =
            sqlx::query_as("SELECT offer_epoch FROM offer_state WHERE id = 1")
                .fetch_one(&self.pool)
                .await?;
        parse_offer_epoch(epoch)
    }
}

fn from_millis(millis: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).expect("non-negative by schema CHECK"))
}

/// Th/// The uptime row, with an upgraded history's age at the upgrade derived from
/// when the identity was created.
async fn uptime_row(conn: &mut sqlx::SqliteConnection) -> Result<Option<Uptime>, DbError> {
    type Row = (
        f64,
        f64,
        f64,
        i64,
        String,
        Option<i64>,
        i64,
        f64,
        f64,
        f64,
        i64,
        Option<i64>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT u.day, u.week, u.month, u.slot, u.history, u.measured_since_slot, \
         u.measured_up_slots, u.measured_day, u.measured_week, u.measured_month, \
         u.proven_days, i.created_at_ms \
         FROM uptime u LEFT JOIN identity i ON i.id = 1 WHERE u.id = 1",
    )
    .fetch_optional(conn)
    .await?;
    let Some((
        day,
        week,
        month,
        slot,
        history,
        since,
        up_slots,
        measured_day,
        measured_week,
        measured_month,
        proven_days,
        created_at_ms,
    )) = row
    else {
        return Ok(None);
    };
    let corrupt = |detail: String| DbError::CorruptRow {
        table: "uptime",
        key: "1".to_owned(),
        detail,
    };
    let slot_of = |slot: i64| u64::try_from(slot).expect("slot is non-negative by schema CHECK");
    // Only an MG that already ran, and so had an identity, upgraded.
    let identity_created_secs = || {
        created_at_ms
            .map(|ms| u64::try_from(ms).unwrap_or(0) / 1000)
            .ok_or_else(|| corrupt("an upgraded uptime history without an identity".to_owned()))
    };
    let measured = |origin| {
        let since = since
            .map(slot_of)
            .ok_or_else(|| corrupt(format!("a {history} uptime history without a start")))?;
        Ok::<_, DbError>(UptimeHistory::Measuring(MeasuredUptime {
            origin,
            since,
            up_slots: slot_of(up_slots),
            recent: UptimeScores {
                day: measured_day,
                week: measured_week,
                month: measured_month,
            },
            proven_days: u32::try_from(proven_days)
                .map_err(|_| corrupt(format!("proven_days {proven_days} out of range")))?,
        }))
    };
    let history = match history.as_str() {
        "upgrade_pending" => UptimeHistory::UpgradePending {
            identity_created_secs: identity_created_secs()?,
        },
        "since_first_up_slot" => measured(UptimeOrigin::FirstUpSlot)?,
        "since_upgrade" => {
            // Measuring starts with the slot after `since`, at the upgrade.
            let upgraded_secs = (since.map_or(0, slot_of) + 1) * UPTIME_SLOT_SECS;
            measured(UptimeOrigin::Upgrade {
                age_secs: upgraded_secs.saturating_sub(identity_created_secs()?),
            })?
        }
        other => return Err(corrupt(format!("unknown uptime history {other:?}"))),
    };
    Ok(Some(Uptime {
        scores: UptimeScores { day, week, month },
        slot: slot_of(slot),
        history,
    }))
}

/// `offer_state` as [`SeatLimits::read`] reads it: the operator, memory,
/// policy, CPU, disk and unlock limits, the monthly data answer and the data
/// per seat.
type SeatLimitsRow = (
    Option<i64>,
    i64,
    i64,
    Option<i64>,
    Option<i64>,
    i64,
    String,
    i64,
);

async fn cpu_capacity_row(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<CpuCapacity>, DbError> {
    let row: Option<(i64, i64, String, i64, i64)> = sqlx::query_as(
        "SELECT benchmark_version, cpu_count, cpu_model, iterations_per_sec, \
         single_core_iterations_per_sec FROM cpu_capacity WHERE id = 1",
    )
    .fetch_optional(conn)
    .await?;
    row.map(|(benchmark_version, cpu_count, cpu_model, total, single)| {
        Ok(CpuCapacity {
            benchmark_version: stored_cpu_capacity_u32(benchmark_version)?,
            cpu_count: NonZeroU32::new(stored_cpu_capacity_u32(cpu_count)?)
                .expect("cpu_count is positive by schema CHECK"),
            cpu_model,
            iterations_per_sec: stored_cpu_capacity_u32(total)?,
            single_core_iterations_per_sec: stored_cpu_capacity_u32(single)?,
        })
    })
    .transpose()
}

type HostPressureRow = (
    i64,
    i64,
    i64,
    i64,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
);

async fn host_pressure_row(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<PressureState>, DbError> {
    let row: Option<HostPressureRow> = sqlx::query_as(
        "SELECT sampled_at_ms, cpu_some_us, io_some_us, memory_some_us, cpu_6h, cpu_3_5d, \
         io_6h, io_3_5d, memory_6h, memory_3_5d, weight_6h, weight_3_5d \
         FROM host_pressure WHERE id = 1",
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(
        |(
            at,
            cpu_us,
            io_us,
            memory_us,
            cpu_6h,
            cpu_3_5d,
            io_6h,
            io_3_5d,
            memory_6h,
            memory_3_5d,
            weight_6h,
            weight_3_5d,
        )| {
            let averages = match (
                cpu_6h,
                cpu_3_5d,
                io_6h,
                io_3_5d,
                memory_6h,
                memory_3_5d,
                weight_6h,
                weight_3_5d,
            ) {
                (
                    Some(cpu_6h),
                    Some(cpu_3_5d),
                    Some(io_6h),
                    Some(io_3_5d),
                    Some(memory_6h),
                    Some(memory_3_5d),
                    Some(weight_6h),
                    Some(weight_3_5d),
                ) => Some(PressureAverages {
                    cpu: ResourceAverages {
                        six_hours: cpu_6h,
                        three_and_a_half_days: cpu_3_5d,
                    },
                    io: ResourceAverages {
                        six_hours: io_6h,
                        three_and_a_half_days: io_3_5d,
                    },
                    memory: ResourceAverages {
                        six_hours: memory_6h,
                        three_and_a_half_days: memory_3_5d,
                    },
                    weights: AverageWeights {
                        six_hours: weight_6h,
                        three_and_a_half_days: weight_3_5d,
                    },
                }),
                (None, None, None, None, None, None, None, None) => None,
                _ => unreachable!("all averages and weights or none by schema CHECK"),
            };
            PressureState {
                last: PressureSample {
                    at: from_millis(at),
                    totals: PressureTotals {
                        cpu_us: u64::try_from(cpu_us).expect("non-negative by schema CHECK"),
                        io_us: u64::try_from(io_us).expect("non-negative by schema CHECK"),
                        memory_us: u64::try_from(memory_us).expect("non-negative by schema CHECK"),
                    },
                },
                averages,
            }
        },
    ))
}

pub(super) fn fresh_offer_epoch() -> OfferEpoch {
    // A CSPRNG draw prevents a refused epoch from recurring after a restore;
    // do not replace it with a derived or sequential value.
    OfferEpoch::from_bytes(rand::random())
}

/// One change to what limits admission ([`Db::update_seats_config`]). `None`
/// keeps the stored value.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SeatsConfigUpdate {
    /// The operator's limit on total seats. `Some(None)` makes it automatic.
    pub(crate) max_seats: Option<Option<u32>>,
    /// Runtime limit from sampled host memory (`crate::seat_capacity`).
    pub(crate) memory_max_seats: Option<u32>,
    /// Runtime limit from the setup-payment publication.
    pub(crate) policy_max_seats: Option<u32>,
    /// Runtime limit from the measured CPU capacity and the publication's
    /// per-seat CPU budget (`crate::seat_capacity`). `Some(None)` removes it.
    pub(crate) cpu_max_seats: Option<Option<u32>>,
    /// Runtime limit from the data filesystem's size and the publication's
    /// per-seat disk figure (`crate::seat_capacity`). `Some(None)` removes it.
    pub(crate) disk_max_seats: Option<Option<u32>>,
    /// Runtime limit from the unlock clock and the publication's unlock
    /// figures (`crate::seat_capacity`).
    pub(crate) unlock_max_seats: Option<u32>,
    /// The operator's monthly data budget.
    pub(crate) monthly_data_budget: Option<MonthlyDataBudget>,
    /// The publication's per-seat monthly data, or its default.
    pub(crate) policy_seat_monthly_data_gb: Option<NonZeroU32>,
    /// The readiness verdict (`crate::seat_readiness`).
    pub(crate) ready_for_new_seats: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SeatsConfig {
    limits: SeatLimits,
    ready_for_new_seats: bool,
}

impl SeatsConfig {
    fn with(self, update: SeatsConfigUpdate) -> Self {
        let limits = self.limits;
        Self {
            limits: SeatLimits {
                max_seats: update.max_seats.unwrap_or(limits.max_seats),
                memory_max_seats: update.memory_max_seats.unwrap_or(limits.memory_max_seats),
                policy_max_seats: update.policy_max_seats.unwrap_or(limits.policy_max_seats),
                cpu_max_seats: update.cpu_max_seats.unwrap_or(limits.cpu_max_seats),
                disk_max_seats: update.disk_max_seats.unwrap_or(limits.disk_max_seats),
                unlock_max_seats: update.unlock_max_seats.unwrap_or(limits.unlock_max_seats),
                monthly_data_budget: update
                    .monthly_data_budget
                    .unwrap_or(limits.monthly_data_budget),
                policy_seat_monthly_data_gb: update
                    .policy_seat_monthly_data_gb
                    .unwrap_or(limits.policy_seat_monthly_data_gb),
            },
            ready_for_new_seats: update
                .ready_for_new_seats
                .unwrap_or(self.ready_for_new_seats),
        }
    }
}

/// What limits total seats (REQ-seat-capacity-default), as `offer_state`
/// stores it. Admission sells up to [`Self::max_seats_total`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SeatLimits {
    /// The operator's limit on total seats; `None` is automatic.
    pub(crate) max_seats: Option<u32>,
    /// Runtime limit from sampled host memory.
    pub(crate) memory_max_seats: u32,
    /// Runtime limit from the setup-payment publication.
    pub(crate) policy_max_seats: u32,
    /// Runtime limit from the measured CPU capacity; `None` while the
    /// publication sets no per-seat CPU budget.
    pub(crate) cpu_max_seats: Option<u32>,
    /// Runtime limit from the data filesystem's size; `None` while the size
    /// is not measured (local E2E, or a failed measurement).
    pub(crate) disk_max_seats: Option<u32>,
    /// Runtime limit from the seats unlocked since the unlock clock started
    /// ([`Db::seat_unlock_clock`]).
    pub(crate) unlock_max_seats: u32,
    /// The operator's monthly data budget, in GB per 30 days. Only
    /// [`MonthlyDataBudget::Gb`] is a data limit.
    pub(crate) monthly_data_budget: MonthlyDataBudget,
    /// The data one seat uses, in GB per 30 days, as the setup-payment
    /// publication states it or its default.
    pub(crate) policy_seat_monthly_data_gb: NonZeroU32,
}

impl SeatLimits {
    pub(super) async fn read(conn: &mut sqlx::SqliteConnection) -> Result<Self, DbError> {
        let (max_seats, memory, policy, cpu, disk, unlock, budget, per_seat): SeatLimitsRow =
            sqlx::query_as(
                "SELECT max_seats, memory_max_seats, policy_max_seats, cpu_max_seats, \
                 disk_max_seats, unlock_max_seats, monthly_data_budget, \
                 policy_seat_monthly_data_gb FROM offer_state WHERE id = 1",
            )
            .fetch_one(conn)
            .await?;
        Ok(Self {
            max_seats: max_seats.map(stored_max_seats).transpose()?,
            memory_max_seats: stored_max_seats(memory)?,
            policy_max_seats: stored_max_seats(policy)?,
            cpu_max_seats: cpu.map(stored_max_seats).transpose()?,
            disk_max_seats: disk.map(stored_max_seats).transpose()?,
            unlock_max_seats: stored_max_seats(unlock)?,
            monthly_data_budget: budget.parse().map_err(|_| DbError::CorruptRow {
                table: "offer_state",
                key: "1".into(),
                detail: "monthly_data_budget is not a monthly data budget token".into(),
            })?,
            policy_seat_monthly_data_gb: stored_data_gb(per_seat)?,
        })
    }

    /// The seat limits the operator's answers make at `seat_monthly_data_gb`:
    /// the maximum, and the seats the monthly data answer covers. An answer
    /// that makes the same limits, such as `not_set` to `unlimited` or 130 to
    /// 140 GB at 65 GB a seat, sells the same offer.
    fn operator(&self, seat_monthly_data_gb: NonZeroU32) -> (Option<u32>, Option<u32>) {
        (
            self.max_seats,
            data_seats(self.monthly_data_budget, seat_monthly_data_gb),
        )
    }

    /// Seats the operator's monthly data budget covers at the published data
    /// per seat, or `None` without a GB budget: neither an unanswered budget
    /// nor an unlimited one limits seats. It does not measure use: a
    /// month-to-date brake, from sampled network counters, would lower this
    /// further once usage nears the budget, and belongs here.
    pub(crate) fn data_max_seats(&self) -> Option<u32> {
        data_seats(self.monthly_data_budget, self.policy_seat_monthly_data_gb)
    }

    /// The seat limit admission enforces: the lowest of the operator's and the
    /// runtime limits. An automatic operator limit and an absent CPU, disk or
    /// data limit do not bind.
    pub(crate) fn max_seats_total(&self) -> u32 {
        [
            self.max_seats,
            Some(self.memory_max_seats),
            Some(self.policy_max_seats),
            self.cpu_max_seats,
            self.disk_max_seats,
            Some(self.unlock_max_seats),
            self.data_max_seats(),
        ]
        .into_iter()
        .flatten()
        .min()
        .expect("the memory, policy and unlock limits always bind")
    }
}

/// Whole seats `budget` covers at `seat_monthly_data_gb` each, or `None`
/// without a GB budget.
fn data_seats(budget: MonthlyDataBudget, seat_monthly_data_gb: NonZeroU32) -> Option<u32> {
    Some(budget.gb()?.get() / seat_monthly_data_gb.get())
}

pub(super) fn available_slots(
    max_seats: u32,
    first_port_base: crate::facts::PortBase,
    active: i64,
    next_no: i64,
) -> u32 {
    let seat_slots = max_seats.saturating_sub(u32::try_from(active).unwrap_or(u32::MAX));
    let next_no = u32::try_from(next_no).unwrap_or(u32::MAX);
    let port_slots = (0..seat_slots)
        .take_while(|offset| {
            crate::facts::SeatNo(next_no.saturating_add(*offset))
                .port_base(first_port_base)
                .is_some()
        })
        .count() as u32;
    seat_slots.min(port_slots)
}

/// SQLite has no unsigned integer, so a price comes back signed; the schema
/// CHECK is what keeps it non-negative.
fn stored_price(msats: i64) -> Msats {
    Msats(u64::try_from(msats).expect("price_msats is non-negative by schema CHECK"))
}

fn stored_data_gb(gb: i64) -> Result<NonZeroU32, DbError> {
    u32::try_from(gb)
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or_else(|| DbError::CorruptRow {
            table: "offer_state",
            key: "1".into(),
            detail: "a monthly data amount is outside the positive u32 domain".into(),
        })
}

fn stored_max_seats(max_seats: i64) -> Result<u32, DbError> {
    u32::try_from(max_seats).map_err(|_| DbError::CorruptRow {
        table: "offer_state",
        key: "1".into(),
        detail: "a seat limit is outside the u32 domain".into(),
    })
}

/// The schema CHECKs keep every `cpu_capacity` number in the u32 domain.
fn stored_cpu_capacity_u32(value: i64) -> Result<u32, DbError> {
    u32::try_from(value).map_err(|_| DbError::CorruptRow {
        table: "cpu_capacity",
        key: "1".into(),
        detail: "a CPU capacity value is outside the u32 domain".into(),
    })
}

pub(super) fn parse_offer_epoch(bytes: Vec<u8>) -> Result<OfferEpoch, DbError> {
    let bytes: [u8; 32] = bytes.try_into().map_err(|_| DbError::CorruptRow {
        table: "offer_state",
        key: "1".into(),
        detail: "offer_epoch is not 32 bytes".into(),
    })?;
    Ok(OfferEpoch::from_bytes(bytes))
}

/// One stored message of the operator's chat with Fedi support. The Nostr
/// boundary owns the chat (SPEC-mg-support-chat); this is only its row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupportRow {
    /// The NIP-17 rumor id, which every copy of the message shares.
    pub rumor_id: String,
    pub from_fedi: bool,
    pub body: String,
    /// Unix seconds, as the author stated it.
    pub created_at: u64,
    /// A Fedi message the operator has not read. Storing a row ignores it:
    /// every new Fedi message starts unread.
    pub unread: bool,
}

/// SQLite stores signed integers. A timestamp past `i64::MAX` is nonsense from
/// a relay, so it clamps: it then sorts last instead of failing the write.
fn stored_secs(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX)
}

impl Db {
    /// Record a support message unless the thread already holds it.
    pub async fn record_support_message(&self, row: &SupportRow) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO support_messages (rumor_id, from_fedi, body, created_at) \
             VALUES (?, ?, ?, ?) ON CONFLICT (rumor_id) DO NOTHING",
        )
        .bind(&row.rumor_id)
        .bind(row.from_fedi)
        .bind(&row.body)
        .bind(stored_secs(row.created_at))
        .execute(&self.pool)
        .await?;
        self.support_changed.send_replace(());
        Ok(())
    }

    /// Wakes after every write to the support thread.
    pub fn subscribe_support(&self) -> tokio::sync::watch::Receiver<()> {
        self.support_changed.subscribe()
    }

    /// The whole support thread, oldest first; a same-second tie keeps
    /// arrival order.
    pub async fn support_messages(&self) -> Result<Vec<SupportRow>, DbError> {
        let rows: Vec<(String, bool, String, i64, bool)> = sqlx::query_as(
            "SELECT rumor_id, from_fedi, body, created_at, from_fedi = 1 AND read = 0 \
             FROM support_messages ORDER BY created_at, rowid",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(rumor_id, from_fedi, body, created_at, unread)| SupportRow {
                    rumor_id,
                    from_fedi,
                    body,
                    created_at: u64::try_from(created_at)
                        .expect("created_at is non-negative by schema CHECK"),
                    unread,
                },
            )
            .collect())
    }

    /// Fedi support messages the operator has not read.
    pub async fn support_unread(&self) -> Result<u64, DbError> {
        let unread: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM support_messages WHERE from_fedi = 1 AND read = 0",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(u64::try_from(unread).expect("a count is non-negative"))
    }

    /// Mark read the Fedi support messages with these rumor ids: the ones
    /// the operator was shown. Unknown ids mark nothing, and nothing goes back
    /// to unread.
    pub async fn mark_support_read(&self, rumor_ids: &[String]) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE support_messages SET read = 1 WHERE from_fedi = 1 \
             AND rumor_id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(rumor_ids).expect("strings serialize"))
        .execute(&self.pool)
        .await?;
        self.support_changed.send_replace(());
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error(transparent)]
    DataRootLock(#[from] anyhow::Error),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("database migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("identity mnemonic error: {0}")]
    Mnemonic(#[from] bip39::Error),
    #[error("data root is bound to the {bound} Manifold environment, not selected {selected}")]
    ManifoldEnvironmentMismatch {
        bound: String,
        selected: ManifoldEnvironment,
    },
    #[error("price {price_msats} msat is too large to store")]
    PriceOutOfRange { price_msats: u64 },
    #[error("cannot set max seats to {requested}; {active} seats are active")]
    SeatLimitBelowActive { requested: u32, active: u32 },
    #[error("onboarding operation requires {expected:?}, but the current stage is {actual:?}")]
    WrongOnboardingStage {
        expected: OnboardingStage,
        actual: OnboardingStage,
    },
    #[error("corrupt {table} row {key}: {detail}")]
    CorruptRow {
        table: &'static str,
        key: String,
        detail: String,
    },
    #[error("seat {seat_id} not found")]
    SeatNotFound { seat_id: SeatId },
    #[error("telemetry capability generation is exhausted")]
    TelemetryGenerationExhausted,
    #[error("Holder authorization issue time exceeds the receiver limit")]
    HolderAuthorizationIssuedAtTooFarFuture,
    #[error("telemetry capability for seat {seat_id} is disabled")]
    TelemetryCapabilityDisabled { seat_id: SeatId },
}

/// Take the single-instance lock, or fail if another daemon holds it
/// (SPEC-admin-socket: one data root belongs to at most one running daemon).
///
/// The lock is acquired before SQLite is opened or migrated and is retained
/// by every [`Db`] clone, spanning onboarding, fleet operation, and detached
/// cleanup that still owns a database handle.
///
/// Contention is retried briefly before failing: any process fork elsewhere
/// in the program (a seat child spawn, a test harness) transiently duplicates
/// the previous holder's lock fd until its exec closes it (CLOEXEC), so a
/// close-then-reopen can race a stranger's fork window. A genuine second
/// instance holds the lock indefinitely and still fails.
async fn lock_data_root(data_root: &Path) -> anyhow::Result<std::fs::File> {
    let path = data_root.join("fleet-manager.lock");
    let file = std::fs::File::create(&path)
        .map_err(|err| anyhow::anyhow!("create lock file {}: {err}", path.display()))?;
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(anyhow::Error::new(err).context(format!("lock {}", path.display())));
            }
        }
    }
    Err(anyhow::anyhow!(
        "another Manifold Fedimint Guardian instance already runs on {}",
        data_root.display(),
    ))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after Unix epoch")
        .as_millis()
        .try_into()
        .expect("current Unix timestamp fits in i64 milliseconds")
}

#[cfg(test)]
#[path = "../tests/db.rs"]
mod tests;
