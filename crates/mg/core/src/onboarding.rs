//! The daemon's operator-owned setup workflow.
//!
//! A fleet opens only after the operator has created or restored its identity,
//! enrolled a Holder authorization or chosen to run without a badge, and
//! configured its initial offer.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::admin::AdminRequest;
use crate::backup::RecoveredFleet;
use crate::db::{Db, OnboardingStage};
use crate::directory::{DirectoryPresence, OnboardingStatus};
use crate::identity::RootMnemonic;
use crate::restore::RestoreError;
use crate::seat_process::SeatProcessConfig;
use crate::wallet::Msats;
use fedi_decentralized_domain::{AdmittedFeaturePolicy, HolderAuthorizationEnvelope};
use fedi_decentralized_manifold_environment::ManifoldEnvironment;

pub struct FetchedHolderAuthorization {
    pub authorization_issued_at: u64,
    pub event_json: String,
    pub authorization: HolderAuthorizationEnvelope,
}

#[async_trait::async_trait]
pub trait HolderAuthorizationFetcher: Send + Sync {
    async fn retained(
        &self,
        identity: &RootMnemonic,
    ) -> anyhow::Result<Vec<HolderAuthorizationEnvelope>>;

    async fn fetch(
        &self,
        identity: &RootMnemonic,
    ) -> anyhow::Result<(Option<FetchedHolderAuthorization>, u64)>;
}

/// One read of the published feature policy, for a host that has no fleet
/// yet.
#[async_trait::async_trait]
pub trait FeaturePolicyReader: Send + Sync {
    async fn read(&self) -> anyhow::Result<Option<AdmittedFeaturePolicy>>;
}

#[derive(Debug, thiserror::Error)]
#[error("this Manifold Fedimint Guardian has not completed setup")]
pub struct NotOnboarded;

/// The network does not offer setup without a badge
/// (`ManifoldEnvironment::badgeless_mg` with the published flag) and no
/// restored seat came from a guardian code, so Holder authorization cannot be
/// skipped.
#[derive(Debug, thiserror::Error)]
#[error(
    "this network does not support setting up a Manifold Fedimint Guardian without a badge yet"
)]
pub struct BadgelessUnavailable;

pub(crate) async fn onboard_as_new(db: &Db) -> anyhow::Result<RootMnemonic> {
    let identity = RootMnemonic::generate()?;
    db.install_identity(&identity).await?;
    tracing::info!(
        safe_to_share = true,
        "created a new Manifold Guardian identity"
    );
    Ok(identity)
}

pub struct Onboarding {
    /// Held across a whole answer, so each answer sees the stage the previous
    /// one made durable.
    operation: tokio::sync::Mutex<()>,
    /// Raised by the answer that settles the final stage. The database is the
    /// durable truth; this only spares [`Onboarding::completed`] from polling.
    completed: tokio::sync::watch::Sender<bool>,
    db: Db,
    process: SeatProcessConfig,
    archive: Arc<dyn crate::backup::BackupArchive>,
    holder_authorizations: Arc<dyn HolderAuthorizationFetcher>,
    holder_status: tokio::sync::Mutex<OnboardingStatus>,
    setup_payments_configured: bool,
    manifold_environment: ManifoldEnvironment,
    feature_policy: Arc<dyn FeaturePolicyReader>,
    /// Whether this network offers setup without a badge, settled by one
    /// feature-policy read per daemon start.
    badgeless_mg: tokio::sync::OnceCell<bool>,
}

impl Onboarding {
    /// Starts the one feature-policy read at once, so it has usually settled
    /// by the time the operator reaches the Holder authorization stage.
    pub fn new(
        db: Db,
        process: SeatProcessConfig,
        archive: Arc<dyn crate::backup::BackupArchive>,
        holder_authorizations: Arc<dyn HolderAuthorizationFetcher>,
        setup_payments_configured: bool,
        manifold_environment: ManifoldEnvironment,
        feature_policy: Arc<dyn FeaturePolicyReader>,
    ) -> Arc<Self> {
        let onboarding = Arc::new(Self {
            operation: tokio::sync::Mutex::new(()),
            completed: tokio::sync::watch::Sender::new(false),
            db,
            process,
            archive,
            holder_authorizations,
            holder_status: tokio::sync::Mutex::new(OnboardingStatus::Checking),
            setup_payments_configured,
            manifold_environment,
            feature_policy,
            badgeless_mg: tokio::sync::OnceCell::new(),
        });
        tokio::spawn({
            let onboarding = onboarding.clone();
            async move {
                onboarding.badgeless_mg().await;
            }
        });
        onboarding
    }

    /// The published `badgeless_mg` flag, or this environment's default when
    /// the policy omits it or cannot be read.
    async fn badgeless_mg(&self) -> bool {
        *self
            .badgeless_mg
            .get_or_init(|| async {
                let published = match self.feature_policy.read().await {
                    Ok(policy) => policy.and_then(|policy| policy.badgeless_mg()),
                    Err(error) => {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "could not read the feature policy; setup without a badge follows the environment default"
                        );
                        None
                    }
                };
                self.manifold_environment.badgeless_mg(published)
            })
            .await
    }

    /// Whether the operator may skip Holder authorization: where the network
    /// offers bring-your-own guardians, or where the restore installed a seat
    /// redeemed from a guardian code, so a host that ran code-based seats can
    /// be restored whatever the flag says. The exception only lets setup
    /// finish; issuing new codes still follows the flag.
    async fn holder_authorization_skippable(&self) -> anyhow::Result<bool> {
        Ok(self.badgeless_mg().await
            || self
                .db
                .list_seats()
                .await?
                .iter()
                .any(|seat| seat.facts.seat_grant.is_some()))
    }

    /// Resolve once every onboarding stage is durable and the fleet may open.
    ///
    /// Resolves immediately on a daemon that onboarded in an earlier life: the
    /// watch only mirrors this process, so the stage is read from the database
    /// first — subscribing before reading, so a stage settled between the two
    /// is not missed.
    pub async fn completed(&self) -> anyhow::Result<()> {
        let mut completed = self.completed.subscribe();
        if self.db.onboarding_stage().await? == OnboardingStage::Complete {
            return Ok(());
        }
        while !*completed.borrow_and_update() {
            completed.changed().await.expect("the sender lives in self");
        }
        Ok(())
    }

    pub async fn answer(&self, request: AdminRequest) -> anyhow::Result<Value> {
        let _one_at_a_time = self.operation.lock().await;
        match self.db.onboarding_stage().await? {
            OnboardingStage::Identity => self.answer_identity(request).await,
            OnboardingStage::HolderAuthorization => self.answer_holder_authorization(request).await,
            OnboardingStage::InitialOffer => self.answer_initial_offer(request).await,
            OnboardingStage::Complete => match request {
                AdminRequest::Onboarding => self.status_json().await,
                _ => already_completed(&request),
            },
        }
    }

    async fn answer_identity(&self, request: AdminRequest) -> anyhow::Result<Value> {
        match request {
            AdminRequest::OnboardAsNew { .. } => {
                onboard_as_new(&self.db).await?;
                Ok(onboarded_new_json())
            }
            AdminRequest::OnboardFromBackup {
                mnemonic,
                acknowledge_original_host_is_gone,
            } => {
                let recovered = self
                    .restore(&mnemonic, acknowledge_original_host_is_gone)
                    .await?;
                tracing::info!(
                    safe_to_share = true,
                    seats = recovered.seats.len(),
                    formed = recovered.formed(),
                    "restored a Manifold Guardian identity and seats"
                );
                Ok(onboarded_restored_json(
                    recovered.seats.len(),
                    recovered.formed(),
                ))
            }
            // Every other verb needs a fleet, and there is no fleet until the
            // identity exists. Saying so — with the discriminant, not only the
            // sentence — is more useful than a connection that refuses to
            // answer.
            _ => Err(NotOnboarded.into()),
        }
    }

    async fn answer_holder_authorization(&self, request: AdminRequest) -> anyhow::Result<Value> {
        match request {
            AdminRequest::Onboarding => self.status_json().await,
            AdminRequest::RefreshHolderAuthorizations => {
                let identity = self.identity().await?;
                match self.holder_authorizations.fetch(&identity).await {
                    Ok((fetched, max_issued_at)) => {
                        if let Some(event) = &fetched {
                            self.db
                                .replace_holder_authorization_event(
                                    event.authorization_issued_at,
                                    &event.event_json,
                                    max_issued_at,
                                )
                                .await?;
                        }
                        *self.holder_status.lock().await = observed_status(
                            &fetched
                                .into_iter()
                                .map(|event| event.authorization)
                                .collect::<Vec<_>>(),
                            Some(now_secs()),
                        );
                    }
                    Err(error) => {
                        *self.holder_status.lock().await = OnboardingStatus::RelayError {
                            error: format!("{error:#}"),
                        };
                    }
                }
                self.status_json().await
            }
            AdminRequest::SkipHolderAuthorization => {
                if !self.holder_authorization_skippable().await? {
                    return Err(BadgelessUnavailable.into());
                }
                self.db.skip_holder_authorization().await?;
                tracing::info!(
                    safe_to_share = true,
                    "skipped Holder authorization; this Manifold Guardian will not advertise until one is enrolled"
                );
                self.status_json().await
            }
            AdminRequest::ShowMnemonic => Ok(crate::admin::mnemonic_json(
                &self.identity().await?.phrase(),
            )),
            AdminRequest::OnboardAsNew { if_needed: true } => {
                Ok(crate::admin::onboarded_already_json())
            }
            AdminRequest::OnboardAsNew { .. } | AdminRequest::OnboardFromBackup { .. } => {
                Err(RestoreError::AlreadyOnboarded.into())
            }
            _ => Err(NotOnboarded.into()),
        }
    }

    async fn answer_initial_offer(&self, request: AdminRequest) -> anyhow::Result<Value> {
        match request {
            // A repeated skip, such as a browser retrying one whose answer it
            // lost, finds its stage already settled.
            AdminRequest::Onboarding | AdminRequest::SkipHolderAuthorization => {
                self.status_json().await
            }
            AdminRequest::ShowMnemonic => Ok(crate::admin::mnemonic_json(
                &self.identity().await?.phrase(),
            )),
            AdminRequest::ConfigureInitialOffer {
                max_seats,
                price_msats,
                monthly_data_budget,
            } => {
                let monthly_data_budget = crate::admin::answered_data_budget(monthly_data_budget)?;
                if price_msats.is_some_and(|price| price > 0) && !self.setup_payments_configured {
                    anyhow::bail!(
                        "this environment has no setup-payment publisher, so a paid seat could never be paid for"
                    );
                }
                let price = self
                    .db
                    .configure_initial_offer(price_msats.map(Msats), max_seats, monthly_data_budget)
                    .await?;
                // Raised only after the final stage is durable.
                self.completed.send_replace(true);
                Ok(json!({
                    "onboarding": "complete",
                    "max_seats": max_seats,
                    "monthly_data_budget": monthly_data_budget,
                    "plans": price.map(|Msats(price_msats)| json!({
                        "InfiniteBestEffort": { "price_msats": price_msats }
                    })).into_iter().collect::<Vec<_>>(),
                }))
            }
            AdminRequest::OnboardAsNew { if_needed: true } => {
                Ok(crate::admin::onboarded_already_json())
            }
            AdminRequest::OnboardAsNew { .. } | AdminRequest::OnboardFromBackup { .. } => {
                Err(RestoreError::AlreadyOnboarded.into())
            }
            _ => Err(NotOnboarded.into()),
        }
    }

    async fn status_json(&self) -> anyhow::Result<Value> {
        let identity = self.identity().await?;
        let retained = self.holder_authorizations.retained(&identity).await?;
        let status = if retained.is_empty() {
            self.holder_status.lock().await.clone()
        } else {
            observed_status(&retained, None)
        };
        let directory = DirectoryPresence {
            service_nostr_pubkey: identity.derive_service_nostr_keys().public_key(),
            onboarding: status,
            latest_mg_version: None,
            going_seat_price: None,
        };
        let current_version = env!("CARGO_PKG_VERSION").parse().expect("valid version");
        let mut value = crate::admin::onboarding_json(
            &identity.derive_service_pubkey().to_string(),
            &directory,
            &current_version,
            self.badgeless_mg().await,
            // No feature policy is bound before onboarding ends.
            false,
        );
        let object = value
            .as_object_mut()
            .expect("onboarding response is an object");
        let stage = self.db.onboarding_stage().await?;
        object.insert(
            "stage".to_owned(),
            json!(match stage {
                OnboardingStage::Identity => "identity",
                OnboardingStage::HolderAuthorization => "holder_authorization",
                OnboardingStage::InitialOffer => "initial_offer",
                OnboardingStage::Complete => "complete",
            }),
        );
        // The decision the skip itself makes, so the setup wizard offers the
        // skip exactly where it succeeds. Only the stage that serves the skip
        // carries it.
        if stage == OnboardingStage::HolderAuthorization {
            object.insert(
                "holder_authorization_skippable".to_owned(),
                json!(self.holder_authorization_skippable().await?),
            );
        }
        object.insert(
            "minimum_max_seats".to_owned(),
            json!(self.db.active_seat_count().await?),
        );
        object.insert("runtime".to_owned(), json!("starting"));
        Ok(value)
    }

    async fn identity(&self) -> anyhow::Result<RootMnemonic> {
        self.db
            .load_identity()
            .await?
            .ok_or_else(|| anyhow::anyhow!("post-identity onboarding stage has no identity"))
    }

    async fn restore(
        &self,
        mnemonic: &str,
        acknowledged: bool,
    ) -> Result<RecoveredFleet, RestoreError> {
        if !acknowledged {
            return Err(RestoreError::NotAcknowledged);
        }
        let identity =
            RootMnemonic::parse(mnemonic.trim()).map_err(|_| RestoreError::InvalidMnemonic)?;
        let recovered = crate::restore::recover(&identity, self.archive.as_ref()).await?;
        crate::restore::install(&self.db, &self.process, &identity, &recovered).await?;
        Ok(recovered)
    }
}

fn observed_status(
    authorizations: &[HolderAuthorizationEnvelope],
    checked_at: Option<u64>,
) -> OnboardingStatus {
    if authorizations.is_empty() {
        OnboardingStatus::NotObserved {
            checked_at: checked_at.unwrap_or_else(now_secs),
        }
    } else {
        let mut holders = authorizations
            .iter()
            .map(|authorization| {
                authorization
                    .holder_authorization
                    .authorization
                    .holder_id_pubkey
                    .0
            })
            .collect::<Vec<_>>();
        holders.sort_by_key(ToString::to_string);
        holders.dedup();
        OnboardingStatus::AuthorizationObserved {
            authorizations: authorizations.len(),
            holders,
            checked_at,
        }
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the epoch")
        .as_secs()
}

/// What the completed stage answers while the fleet has not opened yet.
///
/// The onboarding verbs report what a running fleet reports, because the
/// question they ask has been settled. Everything else reports neither the
/// running answer (there is no fleet) nor `NotOnboarded` (onboarding is done):
/// saying "not onboarded" here would send a browser that just finished the
/// wizard back to its first screen.
fn already_completed(request: &AdminRequest) -> anyhow::Result<Value> {
    match request {
        AdminRequest::OnboardAsNew { if_needed: true } => {
            Ok(crate::admin::onboarded_already_json())
        }
        AdminRequest::OnboardAsNew { .. } | AdminRequest::OnboardFromBackup { .. } => {
            Err(RestoreError::AlreadyOnboarded.into())
        }
        _ => Err(anyhow::anyhow!(
            "this Manifold Fedimint Guardian has completed setup and is starting; its guardians are not open yet"
        )),
    }
}

/// A host that has just minted its identity starts with no seats, so the count
/// is a constant rather than a read.
pub fn onboarded_new_json() -> Value {
    json!({ "onboarded": "new", "seats": 0 })
}

/// A restore reports what came back off the relay: how many seats the phrase
/// recovered, and how many of them had already formed a federation.
pub fn onboarded_restored_json(seats: usize, formed: usize) -> Value {
    json!({
        "onboarded": "restored",
        "seats": seats,
        "formed": formed,
    })
}

#[cfg(test)]
#[path = "../tests/onboarding.rs"]
mod tests;
