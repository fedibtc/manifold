use fedi_decentralized_service_manifold_guardian::{
    DkgCompletionCallback, FEDERATION_METADATA_OBJECT_MAX_BYTES, FEDERATION_NAME_META_FIELD_KEY,
    FederationName, FederationSize, FormationSeatBinding, GetQuoteRequest, GuardianCode,
    GuardianFeeAccount, GuardianFeeRecipient, GuardianTelemetrySeatState, InviteCode,
    ManagerSignature, MetaConsensusBase, MetaFieldKey, MetaFieldValue, MonthlyDataBudget,
    OfferEpoch, SeatCapacityEvent, SeatHealth, ServiceStatus,
};
use fedimint_server::config::driven::{ChildMessage, ChildState, PROTOCOL_VERSION};
use stability_pool_client::common::Account;
use tempfile::TempDir;
use tokio::sync::Notify;

use super::*;
use crate::facts::{DkgCodeSet, SeatNo};
use crate::fedimint_api::FedimintApi;
use crate::fedimintd_features::Features;
use crate::seat::SeatPhase;
use crate::seat_process::fake::{
    FAKE_FEDI_SOCIAL_INSTANCE_ID, FAKE_LNV2_INSTANCE_ID, FAKE_META_INSTANCE_ID, FakeApiState,
    FakeDkgStep, FakeSeatChildHandle, FakeSeatProcessSpawner, block_forever, reserved_port_base,
    write_fake_fedimintd,
};
use crate::seat_process::{BitcoindConfig, seat_data_dir};
use crate::seat_readiness::{
    ReadinessOutcome, ReadinessReport, UPTIME_SLOT_SECS, UptimeComparison, UptimePermille,
    UptimeScores, UptimeWaitSecs,
};
use crate::transfer_state::TransferStatus;
use crate::wallet::NoWallet;
use crate::wallet::testutil::GatedRefundWallet;

#[path = "transfer_binding.rs"]
mod transfer_binding;
#[path = "transfer_import.rs"]
mod transfer_import;
#[path = "transfer_source.rs"]
mod transfer_source;

/// The state the telemetry listing states for one seat.
fn telemetry_state(fleet: &Fleet, seat_id: &SeatId) -> GuardianTelemetrySeatState {
    fleet
        .telemetry_seats()
        .unwrap()
        .into_iter()
        .find(|seat| seat.seat_id == *seat_id)
        .expect("every known seat is listed")
        .state
}

fn owned_seat(fleet: &Fleet, fa_id: &FaId, seat_id: &SeatId) -> Result<Arc<Seat>, SeatVerbError> {
    let seat = fleet
        .seat_by_id(seat_id)
        .ok_or(SeatVerbError::UnknownSeat)?;
    if seat.facts().fa_id != *fa_id {
        return Err(SeatVerbError::UnknownSeat);
    }
    Ok(seat)
}

#[tokio::test]
async fn restored_retirement_fences_override_missing_directory_and_never_spawn() {
    use crate::transfer_state::OutgoingTransfer;
    for phase in [OutgoingTransfer::Stopped, OutgoingTransfer::Removed] {
        let temp = TempDir::new().unwrap();
        let mut config = config(&temp, 1, reserved_port_base(1)).await;
        // The same retirement fences apply on the production Bitcoin network.
        config.process.bitcoin_network = bitcoin::Network::Bitcoin;
        let spawner = Arc::new(FakeSeatProcessSpawner::default());
        config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
        let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
            .await
            .unwrap();
        let (fa_id, seat_id) = create_free_seat(&fleet, 140).await;
        fleet.shutdown().await;
        fleet
            .db
            .record_formed(&seat_id, &InviteCode("retained-test-invite".into()))
            .await
            .unwrap();
        assert!(fleet.db.retire_for_transfer(&seat_id).await.unwrap());
        if phase == OutgoingTransfer::Removed {
            assert!(fleet.db.record_transfer_removal(&seat_id).await.unwrap());
        }
        let prior_spawns = spawner.spawn_count();
        drop(fleet);
        let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
        let seat = owned_seat(&reopened, &fa_id, &seat_id).unwrap();
        let (status, listed) = if phase == OutgoingTransfer::Removed {
            (TransferStatus::Removed, GuardianTelemetrySeatState::Removed)
        } else {
            (
                TransferStatus::Transferred,
                GuardianTelemetrySeatState::Transferred,
            )
        };
        assert!(matches!(
            seat.report().await.unwrap(),
            SeatReport::Active { phase: SeatPhase::Transfer { status: found }, .. } if found == status
        ));
        // The seat keeps its formed invite, but its guardian is stopped for
        // good: telemetry must not list it as a seat to scrape.
        assert_eq!(telemetry_state(&reopened, &seat_id), listed);
        assert!(matches!(
            seat.start_dkg(&[], None).await,
            Err(SeatVerbError::WrongState { .. })
        ));
        assert!(matches!(
            seat.restart_dkg(&[]).await,
            Err(SeatVerbError::WrongState { .. })
        ));
        seat.watchdog_tick_for_test().await;
        assert_eq!(spawner.spawn_count(), prior_spawns);
        // Every retirement phase fences spawning and releases capacity.
        assert_eq!(reopened.db.active_seat_count().await.unwrap(), 0);
        reopened.shutdown().await;
    }
}

impl Fleet {
    async fn configure_fake_child(
        &self,
        seat_id: &SeatId,
        state: FakeApiState,
    ) -> FakeSeatChildHandle {
        self.config
            .process_spawner
            .fake()
            .configure(seat_id, state)
            .await
    }

    async fn form_fake_child(
        &self,
        seat_id: &SeatId,
        mut state: FakeApiState,
    ) -> FakeSeatChildHandle {
        let already_formed = matches!(
            self.seat_by_id(seat_id).unwrap().report().await.unwrap(),
            SeatReport::Active {
                phase: SeatPhase::Running { .. },
                ..
            }
        );
        state.complete_dkg = true;
        state.consensus_running = already_formed;
        let child = self.configure_fake_child(seat_id, state).await;
        let seat = self.seat_by_id(seat_id).unwrap();
        if !already_formed {
            let codes = scripted_dkg_codes(self, &seat.facts().fa_id, seat_id).await;
            start_dkg(self, &seat.facts().fa_id, seat_id, &codes)
                .await
                .unwrap();
            tokio::time::timeout(EVENTUALLY, async {
                loop {
                    if matches!(
                        seat.report().await.unwrap(),
                        SeatReport::Active {
                            phase: SeatPhase::Running { .. },
                            ..
                        }
                    ) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("fake driven child persists its configuration");
        }
        seat.watchdog_tick_for_test().await;
        child
    }
}

async fn dkg_code(
    fleet: &Fleet,
    fa_id: &FaId,
    seat_id: &SeatId,
    leader: Option<&FederationName>,
) -> Result<GuardianCode, SeatVerbError> {
    let seat = owned_seat(fleet, fa_id, seat_id)?;
    seat.reject_decommissioned()?;
    seat.dkg_code(leader).await
}

async fn start_dkg(
    fleet: &Fleet,
    fa_id: &FaId,
    seat_id: &SeatId,
    codes: &[GuardianCode],
) -> Result<(), SeatVerbError> {
    let seat = owned_seat(fleet, fa_id, seat_id)?;
    seat.reject_decommissioned()?;
    seat.start_dkg(codes, None).await
}

async fn start_dkg_with_callback(
    fleet: &Fleet,
    fa_id: &FaId,
    seat_id: &SeatId,
    codes: &[GuardianCode],
    callback: &DkgCompletionCallback,
) -> Result<(), SeatVerbError> {
    let seat = owned_seat(fleet, fa_id, seat_id)?;
    seat.reject_decommissioned()?;
    let origin = fleet
        .config()
        .push_gateway_origin
        .as_ref()
        .expect("test callback origin");
    let callback = origin.validate(callback).expect("valid test callback");
    seat.start_dkg(codes, Some(callback)).await
}

async fn restart_dkg(
    fleet: &Fleet,
    fa_id: &FaId,
    seat_id: &SeatId,
    codes: &[GuardianCode],
) -> Result<ServiceStatus, SeatVerbError> {
    let seat = owned_seat(fleet, fa_id, seat_id)?;
    seat.reject_decommissioned()?;
    seat.restart_dkg(codes).await
}

fn test_key(name: &str) -> secp256k1::XOnlyPublicKey {
    let mut seed = [0_u8; 32];
    seed[..name.len()].copy_from_slice(name.as_bytes());
    secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, &seed)
        .unwrap()
        .x_only_public_key()
        .0
}

fn signature(byte: u8) -> ManagerSignature {
    ManagerSignature(secp256k1::schnorr::Signature::from_byte_array([byte; 64]))
}

fn input(
    offer_epoch: OfferEpoch,
    quote: u8,
    _expires_at: u64,
    price_msats: u64,
    refund: u8,
) -> VerifiedCreateSeat {
    let fa_id = FaId(test_key("fi"));
    VerifiedCreateSeat {
        fa_id,
        quote_id: QuoteId([quote; 32]),
        quote_terms: QuoteTerms {
            quote_nonce: [quote; 32],
            offer_epoch,
            request: GetQuoteRequest {
                fa_id,
                fedimintd_version: "0.0.0-test".parse().expect("valid test version"),
                federation_size: FederationSize(7),
                plan: Plan::InfiniteBestEffort { price_msats: 0 },
                payment_federation_id: None,
                refund_issuance: None,
                seat_grant: None,
            },
            price_msats,
            payment: None,
        },
        payment: if price_msats != 0 {
            VerifiedPayment::TestRefund {
                federation_id: FederationId("test-payment-federation".to_owned()),
                transaction: RefundTransaction(vec![refund; 32]),
            }
        } else {
            VerifiedPayment::Free
        },
        seat_grant: None,
    }
}

async fn current_input(
    fleet: &Fleet,
    quote: u8,
    expires_at: u64,
    price_msats: u64,
    refund: u8,
) -> VerifiedCreateSeat {
    input(
        fleet.db.offer_epoch().await.unwrap(),
        quote,
        expires_at,
        price_msats,
        refund,
    )
}

/// A data root a fleet can be opened against: onboarded, as a real one is
/// before its daemon reaches [`Fleet::open`].
/// A setup-payment policy that lets MGs start guardian transfers.
fn transfer_policy()
-> tokio::sync::watch::Receiver<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>> {
    policy_with_transfer_flag("guardian_transfer_v2", Some(true))
}

/// A setup-payment policy with the given current or retired transfer flag.
fn policy_with_transfer_flag(
    field: &str,
    flag: Option<bool>,
) -> tokio::sync::watch::Receiver<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>> {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
    });
    if let Some(flag) = flag {
        content[field] = serde_json::json!(flag);
    }
    let policy = fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
        content.to_string().as_bytes(),
    )
    .expect("test policy parses")
    .features()
    .clone();
    assert_eq!(
        policy.guardian_transfer_v2(),
        if field == "guardian_transfer_v2" {
            flag
        } else {
            None
        }
    );
    tokio::sync::watch::channel(Some(policy)).1
}

async fn config(temp: &TempDir, max_seats: u32, first_port_base: PortBase) -> FleetConfig {
    let db = Db::open(temp.path()).await.unwrap();
    if db.load_identity().await.unwrap().is_none() {
        crate::onboarding::onboard_as_new(&db).await.unwrap();
    }
    db.complete_onboarding_for_test(Some(max_seats))
        .await
        .unwrap();
    drop(db);
    FleetConfig {
        fedimintd_features_policy: tokio::sync::watch::channel(None).1,
        transfer_source: Arc::new(crate::transfer_source::UnavailableTransferSource),
        replacement_guardian_verifier: Arc::new(
            crate::replacement_guardian::UnverifiedReplacementGuardian,
        ),
        guardian_config_validator: Arc::new(crate::transfer_native::RejectGuardianConfig),
        process_spawner: SeatProcessSpawner::Fake(Arc::new(
            crate::seat_process::fake::FakeSeatProcessSpawner::default(),
        )),
        manifold_environment:
            fedi_decentralized_manifold_environment::ManifoldEnvironment::Development,
        first_port_base,
        respawn: RespawnPolicy::default(),
        setup_payments_configured: true,
        guardian_verification_fee_account: Some(guardian_verification_fee_account()),
        // Tests hold the relay down and watch the retry land; a
        // production cadence would only make them slow.
        backup_scan_interval: Duration::from_millis(10),
        push_gateway_origin: None,
        push_callback_retry_interval: std::time::Duration::from_millis(10),
        completion_callback_invoker: Arc::new(crate::push_callback::TestCallbackInvoker),
        process: SeatProcessConfig {
            data_root: temp.path().to_owned(),
            fedimintd: write_fake_fedimintd(temp.path(), &block_forever()).await,
            bitcoin_network: bitcoin::Network::Regtest,
            iroh_dns: "https://dns.iroh.link/pkarr".parse().unwrap(),
            bitcoin_backend: crate::seat_process::BitcoinBackend::Bitcoind {
                primary: BitcoindConfig {
                    url: "http://127.0.0.1:18443".to_owned(),
                    username: "user".to_owned(),
                    password: "pass".to_owned(),
                },
                esplora_fallback: None,
            },
        },
    }
}

async fn open_fleet(
    config: FleetConfig,
    wallet: Arc<dyn crate::wallet::EcashWallet>,
) -> anyhow::Result<Fleet> {
    let db = Db::open(&config.process.data_root).await?;
    Fleet::open(db, config, wallet).await
}

fn raw_commitment(response: Vec<u8>, byte: u8) -> SignedResponse<CreateSeatResponse> {
    SignedResponse::from_parts(response, signature(byte))
}

fn commitment(
    byte: u8,
) -> impl FnOnce(&SeatId) -> anyhow::Result<SignedResponse<CreateSeatResponse>> {
    move |seat_id| {
        Ok(raw_commitment(
            format!("created:{seat_id}").into_bytes(),
            byte,
        ))
    }
}

fn refusal_commitment(
    byte: u8,
) -> impl FnOnce(
    RefusalReason,
    Option<&RefundTransaction>,
) -> anyhow::Result<SignedResponse<CreateSeatResponse>> {
    move |_, _| Ok(raw_commitment(vec![byte], byte))
}

fn committed_seat_id(commitment: &SignedResponse<CreateSeatResponse>) -> SeatId {
    let id = std::str::from_utf8(commitment.as_parts().0)
        .unwrap()
        .strip_prefix("created:")
        .unwrap();
    SeatId::new(id).unwrap()
}

fn far_future() -> u64 {
    u64::try_from(crate::db::now_ms() / 1000).unwrap() + 60
}

/// Deterministic guardian consensus keys, matching the domain crate's own
/// fixture: the first four multiples of the secp256k1 generator.
/// For what is about to happen, however long a busy machine takes over it. Nothing
/// else makes it happen later.
const EVENTUALLY: Duration = Duration::from_secs(20);

/// As [`EVENTUALLY`], for a child that is replaced or gets its request again. Below
/// `DKG_START_TIMEOUT`, after which that happens for another reason.
const BEFORE_START_TIMEOUT: Duration = Duration::from_secs(8);

const FIXTURE_GUARDIAN_KEYS: [&str; 4] = [
    "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
    "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
    "02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13",
];

/// A four-guardian final config whose meta module sits at
/// [`FAKE_META_INSTANCE_ID`] rather than at instance 0, so a reader that
/// assumed a fixed instance id would find nothing.
fn fixture_client_config() -> fedimint_core::config::ClientConfig {
    use fedimint_core::config::{ClientModuleConfig, GlobalClientConfig, PeerUrl};
    use fedimint_core::core::ModuleKind;
    use fedimint_core::encoding::DynRawFallback;
    use fedimint_core::module::{CoreConsensusVersion, ModuleConsensusVersion};
    use fedimint_core::secp256k1::PublicKey;
    use fedimint_core::util::SafeUrl;

    let api_endpoints = (0..4)
        .map(|index| {
            (
                fedimint_core::PeerId::from(index as u16),
                PeerUrl {
                    url: SafeUrl::parse(&format!(
                        "iroh://{}",
                        iroh_base_035::SecretKey::from_bytes(&[0x60 + index as u8; 32]).public()
                    ))
                    .unwrap(),
                    name: format!("guardian-{index}"),
                },
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let broadcast_public_keys = (0..4)
        .map(|index| {
            (
                fedimint_core::PeerId::from(index as u16),
                FIXTURE_GUARDIAN_KEYS[index].parse::<PublicKey>().unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();

    fedimint_core::config::ClientConfig {
        global: GlobalClientConfig {
            api_endpoints,
            broadcast_public_keys: Some(broadcast_public_keys),
            consensus_version: CoreConsensusVersion::new(2, 1),
            meta: std::collections::BTreeMap::new(),
        },
        modules: std::collections::BTreeMap::from([
            (
                0,
                ClientModuleConfig {
                    kind: ModuleKind::from_static_str("mint"),
                    version: ModuleConsensusVersion::new(2, 0),
                    config: DynRawFallback::Raw {
                        module_instance_id: 0,
                        raw: vec![0xde, 0xad, 0xbe, 0xef],
                    },
                },
            ),
            (
                FAKE_META_INSTANCE_ID,
                ClientModuleConfig {
                    kind: ModuleKind::from_static_str("meta"),
                    version: ModuleConsensusVersion::new(0, 0),
                    config: DynRawFallback::Raw {
                        module_instance_id: FAKE_META_INSTANCE_ID,
                        raw: vec![0x01],
                    },
                },
            ),
            (
                FAKE_LNV2_INSTANCE_ID,
                ClientModuleConfig {
                    kind: ModuleKind::from_static_str("lnv2"),
                    version: ModuleConsensusVersion::new(0, 0),
                    config: DynRawFallback::Raw {
                        module_instance_id: FAKE_LNV2_INSTANCE_ID,
                        raw: vec![0x02],
                    },
                },
            ),
        ]),
    }
}

/// The invite code this seat's own fedimintd would hand out, naming `peer`.
fn fixture_invite_code(config: &fedimint_core::config::ClientConfig, peer: u16) -> String {
    fedimint_core::invite_code::InviteCode::new(
        config.global.api_endpoints[&fedimint_core::PeerId::from(peer)]
            .url
            .clone(),
        fedimint_core::PeerId::from(peer),
        config.calculate_federation_id(),
        None,
    )
    .to_string()
}

/// A running seat whose fedimintd serves the fixture federation, with this
/// guardian being `peer`.
fn running_federation(peer: u16, meta_consensus: Option<Vec<u8>>) -> FakeApiState {
    let config = fixture_client_config();
    FakeApiState {
        consensus_running: true,
        invite_code: Some(fixture_invite_code(&config, peer)),
        client_config: Some(serde_json::to_value(&config).unwrap()),
        meta_consensus,
        ..Default::default()
    }
}

/// A seat's guardian samples its active wallets as soon as it serves, without
/// waiting for its federation's first session, and the sample counts as
/// complete however the guardian arrived.
#[tokio::test]
async fn healthy_seat_samples_wallets_as_soon_as_it_serves() {
    use fedimint_core::backup::BackupStatistics;

    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 142).await;
    fleet
        .form_fake_child(
            &seat_id,
            FakeApiState {
                wallet_backups: Some(BackupStatistics {
                    refreshed_1m: 7,
                    ..Default::default()
                }),
                ..running_federation(0, None)
            },
        )
        .await;
    // The worker dates the observation, so look for the first row even if
    // midnight UTC passes before the test reads it.
    let sample = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(sample) = sqlx::query_as::<_, (i64, bool)>(
                "SELECT wallet_count, complete FROM active_wallet_samples
                 WHERE quote_id = ? ORDER BY utc_day LIMIT 1",
            )
            .bind(seat_id.as_bytes().as_slice())
            .fetch_optional(fleet.db.pool())
            .await
            .unwrap()
            {
                break sample;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("a serving seat samples without waiting for a session");
    assert_eq!(sample, (7, true));
    fleet.shutdown().await;
}

fn fee_account(byte: u8) -> Account {
    crate::guardian_fee::GuardianFeeAccountKey::from_secret_bytes(&[byte; 32]).account()
}

fn fee_recipient(account: Account, weight: u64) -> GuardianFeeRecipient {
    GuardianFeeRecipient::new(GuardianFeeAccount::try_from(account).unwrap(), weight)
}

/// A published minimum of zero: these cases are about everything except the
/// floor, so they pass the one value that admits any rate.
const NO_FEE_FLOOR: crate::guardian_fee::FeeRequirements = crate::guardian_fee::FeeRequirements {
    min_send_ppm: 0,
    min_fedi_fee_ppm: 0,
    fedi_account: None,
};

fn guardian_verification_fee_account() -> Account {
    fee_account(0x31)
}

/// The fee requirements of a deployment that publishes a Fedi minimum of 100
/// ppm and has a Guardian Verification Fee account.
fn published_fees() -> crate::guardian_fee::FeeRequirements {
    crate::guardian_fee::FeeRequirements {
        min_send_ppm: fedi_decentralized_domain::DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM,
        min_fedi_fee_ppm: 100,
        fedi_account: Some(guardian_verification_fee_account()),
    }
}

/// The same deployment before Fedi publishes its minimum.
fn ordinary_fees() -> crate::guardian_fee::FeeRequirements {
    crate::guardian_fee::FeeRequirements {
        min_fedi_fee_ppm: 0,
        ..published_fees()
    }
}

fn guardian_fee_recipients(ours: &Account) -> Vec<GuardianFeeRecipient> {
    let mut recipients = [
        fee_recipient(ours.clone(), crate::guardian_fee::GUARDIAN_RECIPIENT_WEIGHT),
        fee_recipient(
            fee_account(0x21),
            crate::guardian_fee::GUARDIAN_RECIPIENT_WEIGHT,
        ),
        fee_recipient(
            fee_account(0x22),
            crate::guardian_fee::GUARDIAN_RECIPIENT_WEIGHT,
        ),
        fee_recipient(
            fee_account(0x23),
            crate::guardian_fee::GUARDIAN_RECIPIENT_WEIGHT,
        ),
        fee_recipient(fee_account(0x30), crate::guardian_fee::FA_RECIPIENT_WEIGHT),
        fee_recipient(
            guardian_verification_fee_account(),
            crate::guardian_fee::GUARDIAN_VERIFICATION_FEE_WEIGHT,
        ),
    ];
    recipients.sort_by_key(|recipient| recipient.account.as_account().id());
    recipients.into_iter().collect()
}

fn fixture_guardians(ours: &Account) -> Vec<Account> {
    [
        ours.clone(),
        fee_account(0x21),
        fee_account(0x22),
        fee_account(0x23),
    ]
    .into()
}

/// Sign a seat binding for `peer` under `keys`, the way that seat's MG
/// would.
fn peer_binding_signed_by(
    config: &fedimint_core::config::ClientConfig,
    peer: usize,
    keys: &nostr_sdk::Keys,
    guardian_fee_account: Account,
) -> fedi_decentralized_domain::MgPeerAttestation {
    use fedi_decentralized_domain::{
        MgPeerAttestation, MgPeerAttestationStatement, ProtocolV1, Pubkey, SchnorrSignatureProof,
        Timestamp, federation_seats,
    };

    let federation = federation_seats(config).unwrap();
    let seat = &federation.seats()[peer];
    let attestation = MgPeerAttestationStatement {
        mg_pubkey: Pubkey(keys.public_key().to_string()),
        federation_id: federation.federation_id().clone(),
        federation_config_hash: federation.federation_config_hash().clone(),
        peer_id: seat.peer_id.clone(),
        guardian_identity: seat.guardian_identity.clone(),
        guardian_fee_account,
        issued_at: Timestamp(1_700_000_000),
    };
    let signature = keys.sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(
        attestation.digest().unwrap(),
    ));
    MgPeerAttestation {
        version: ProtocolV1,
        attestation,
        proof: SchnorrSignatureProof { signature },
    }
}

/// The deterministic MG identity fixtures use for `peer`, shared between
/// directory bindings and the endpoint-signed DKG transcript so the two
/// halves of the seat-binding validation agree.
fn peer_mg_keys(peer: usize) -> nostr_sdk::Keys {
    nostr_sdk::Keys::new(
        nostr_sdk::SecretKey::from_slice(&[0x40 + peer as u8; 32])
            .expect("fixed test scalar is valid"),
    )
}

/// Sign a seat binding for `peer` under its deterministic fixture MG
/// identity, the way a sibling guardian's MG would.
fn peer_binding(
    config: &fedimint_core::config::ClientConfig,
    peer: usize,
    guardian_fee_account: Account,
) -> fedi_decentralized_domain::MgPeerAttestation {
    peer_binding_signed_by(config, peer, &peer_mg_keys(peer), guardian_fee_account)
}

/// A canonical directory covering every seat of the fixture config, with
/// every seat bound to a throwaway identity. Structurally impeccable — every
/// signature verifies — which is exactly what a directory assembled by an
/// attacker holding only its own generated keys looks like.
fn fixture_directory(config: &fedimint_core::config::ClientConfig) -> String {
    fedi_decentralized_domain::MgSeatBindings::new(
        (0..4).map(|peer| peer_binding(config, peer, fee_account(0x20 + peer as u8))),
    )
    .unwrap()
    .canonical_string()
    .unwrap()
}

fn guardian_fee_directory(config: &fedimint_core::config::ClientConfig, ours: &Account) -> String {
    let accounts = [
        ours.clone(),
        fee_account(0x21),
        fee_account(0x22),
        fee_account(0x23),
    ];
    fedi_decentralized_domain::MgSeatBindings::new(
        accounts
            .into_iter()
            .enumerate()
            .map(|(peer, account)| peer_binding(config, peer, account)),
    )
    .unwrap()
    .canonical_string()
    .unwrap()
}

fn formation_seat_bindings(directory: &str) -> Vec<FormationSeatBinding> {
    fedi_decentralized_domain::MgSeatBindings::parse_canonical(directory)
        .unwrap()
        .seat_bindings()
        .iter()
        .map(|binding| {
            let peer = binding.attestation.peer_id.0.parse::<u8>().unwrap();
            let signature = iroh_base_035::SecretKey::from_bytes(&[0x60 + peer; 32])
                .sign(&binding.attestation.seat_endpoint_proof_message().unwrap());
            FormationSeatBinding {
                attestation: binding.clone(),
                endpoint_proof: fedi_decentralized_domain::SeatEndpointProof {
                    signature: signature.to_bytes().to_vec(),
                },
            }
        })
        .collect()
}

fn fixture_dkg_codes(count: usize) -> DkgCodeSet {
    let codes = (0..count)
        .map(|index| bare_dkg_code(endpoint_setup(index)))
        .collect::<Vec<_>>();
    DkgCodeSet::validate(&codes, FederationSize(count as u16), &codes[0]).unwrap()
}

fn endpoint_setup(index: usize) -> fedimint_core::setup_code::PeerSetupCode {
    use fedimint_core::setup_code::{PeerEndpoints, PeerSetupCode};

    let index = u8::try_from(index).expect("test endpoint index fits u8");
    let api_secret_bytes = [0x60 + index; 32];
    let p2p_secret_bytes = [0x70 + index; 32];
    PeerSetupCode {
        name: format!("guardian-{index:02}"),
        endpoints: PeerEndpoints::Iroh {
            api_pk: iroh_base_035::SecretKey::from_bytes(&api_secret_bytes).public(),
            p2p_pk: iroh_base_035::SecretKey::from_bytes(&p2p_secret_bytes).public(),
        },
        federation_name: None,
        disable_base_fees: None,
        enabled_modules: None,
        federation_size: None,
        network: bitcoin::Network::Regtest,
        fedimint_version: fedimint_core::version::DkgVersion::parse(
            fedi_decentralized_service_manifold_guardian::FEDIMINTD_VERSION_0_1,
        )
        .expect("FEDIMINTD_VERSION_0_1 is valid SemVer"),
    }
}

fn bare_dkg_code(setup: fedimint_core::setup_code::PeerSetupCode) -> GuardianCode {
    use fedimint_core::base32::{self, FEDIMINT_PREFIX};

    GuardianCode(base32::encode_prefixed(FEDIMINT_PREFIX, &setup))
}

async fn scripted_dkg_codes(fleet: &Fleet, fa_id: &FaId, seat_id: &SeatId) -> Vec<GuardianCode> {
    let own_code = dkg_code(fleet, fa_id, seat_id, None).await.unwrap();
    let mut codes = vec![own_code];
    codes.extend(fixture_dkg_codes(6).iter().cloned());
    codes
}

async fn create_free_seat(fleet: &Fleet, quote: u8) -> (FaId, SeatId) {
    let input = current_input(fleet, quote, far_future(), 0, 0).await;
    create_seat_from_input(fleet, quote, input).await
}

/// A seat its operator gave away with a guardian code.
async fn create_grant_seat(fleet: &Fleet, quote: u8) -> SeatId {
    let issued = fleet.create_seat_grant(None).await.unwrap();
    let mut input = current_input(fleet, quote, far_future(), 0, 0).await;
    input.seat_grant = Some(issued.grant);
    create_seat_from_input(fleet, quote, input).await.1
}

async fn create_seat_from_input(
    fleet: &Fleet,
    quote: u8,
    input: VerifiedCreateSeat,
) -> (FaId, SeatId) {
    let fa_id = input.fa_id;
    let commitment = fleet
        .create_seat(input, commitment(quote), refusal_commitment(quote))
        .await
        .unwrap();
    (fa_id, committed_seat_id(&commitment))
}

#[tokio::test]
async fn create_is_atomic_idempotent_and_rebuilds_as_live() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(2)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let first_epoch = fleet.db.offer_epoch().await.unwrap();
    let first = fleet
        .create_seat(
            input(first_epoch, 1, far_future(), 0, 0),
            commitment(1),
            refusal_commitment(1),
        )
        .await
        .unwrap();
    let replay = fleet
        .create_seat(
            input(first_epoch, 1, far_future(), 0, 0),
            commitment(1),
            |_, _| panic!("a replay must never refuse an accepted quote"),
        )
        .await
        .unwrap();
    // The commitment is re-signed rather than re-served, so the replay is the
    // same acceptance, not the same bytes.
    assert_eq!(first.as_parts().0, replay.as_parts().0);
    assert_eq!(fleet.db.list_seats().await.unwrap().len(), 1);
    assert_eq!(fleet.available_slots().await, 0);
    assert_ne!(fleet.db.offer_epoch().await.unwrap(), first_epoch);
    let first_id = committed_seat_id(&first);
    let first_no = fleet.db.list_seats().await.unwrap()[0].facts.seat_no;
    assert!(fleet.decommission_seat(&first_id).await.unwrap());
    assert!(!fleet.decommission_seat(&first_id).await.unwrap());
    let stale = fleet
        .create_seat(
            input(first_epoch, 7, far_future(), 0, 0),
            commitment(7),
            refusal_commitment(7),
        )
        .await
        .unwrap();
    assert_eq!(stale, raw_commitment(vec![7], 7));
    let second = fleet
        .create_seat(
            current_input(&fleet, 4, far_future(), 0, 0).await,
            commitment(4),
            refusal_commitment(4),
        )
        .await
        .unwrap();
    let _second_id = committed_seat_id(&second);
    let seats = fleet.db.list_seats().await.unwrap();
    assert_eq!(seats.len(), 2);
    assert_ne!(seats[1].facts.seat_no, first_no);
    fleet.shutdown().await;
    drop(fleet);

    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    assert_eq!(reopened.seat_summaries().await.unwrap().len(), 2);
    assert_eq!(reopened.available_slots().await, 0);
    reopened.shutdown().await;
}

#[tokio::test]
async fn accepted_replay_repairs_a_missing_runtime_registry_entry() {
    let temp = TempDir::new().unwrap();
    let fleet = open_fleet(
        config(&temp, 1, reserved_port_base(1)).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    let epoch = fleet.db.offer_epoch().await.unwrap();
    let accepted = fleet
        .create_seat(
            input(epoch, 24, far_future(), 0, 0),
            commitment(24),
            refusal_commitment(24),
        )
        .await
        .unwrap();
    let seat_id = committed_seat_id(&accepted);
    let removed = fleet
        .seats
        .write()
        .expect("seat registry lock is never poisoned")
        .remove(&seat_id)
        .unwrap();
    removed.stop().await;

    fleet
        .create_seat(
            input(epoch, 24, far_future(), 0, 0),
            commitment(24),
            |_, _| panic!("a durable acceptance must dominate the changed epoch"),
        )
        .await
        .unwrap();
    assert!(fleet.seat_by_id(&seat_id).is_some());
    assert_eq!(fleet.db.list_seats().await.unwrap().len(), 1);
    fleet.shutdown().await;
}

#[tokio::test]
async fn imported_startup_and_replay_use_original_keys_and_refuse_missing_material() {
    use crate::transfer_native::tests::{CoreConfigValidator, material, native_config};
    use fedi_decentralized_service_manifold_guardian::{Locator, SeatTransferGrant, Timestamp};

    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.guardian_config_validator = Arc::new(CoreConfigValidator);
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let epoch = fleet.db.offer_epoch().await.unwrap();
    let fa = secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, &[51; 32]).unwrap();
    let make_input = || {
        let mut input = input(epoch, 145, far_future(), 0, 0);
        input.fa_id = FaId(fa.x_only_public_key().0);
        input
    };
    let accepted = fleet
        .create_seat(make_input(), commitment(145), refusal_commitment(145))
        .await
        .unwrap();
    let seat_id = committed_seat_id(&accepted);
    let removed = fleet.seats.write().unwrap().remove(&seat_id).unwrap();
    removed.stop().await;
    let facts = removed.facts().clone();
    let native = native_config();
    let package = material(&native);
    let now = (crate::db::now_ms() / 1000) as u64;
    let grant = SeatTransferGrant {
        ts: Timestamp(now),
        fa_id: make_input().fa_id,
        federation_id: FederationId(native.calculate_federation_id().to_string()),
        source: Locator::new(
            fedi_iroh_rpc::iroh::EndpointAddr::new(
                fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[52; 32]).public(),
            ),
            fa.x_only_public_key().0,
        ),
        source_seat_id: SeatId::from(QuoteId([146; 32])),
        destination_service_pubkey: fleet.identity.derive_service_pubkey(),
        destination_seat_id: seat_id.clone(),
    };
    let signed =
        fedi_decentralized_service_manifold_guardian::SignedRequest::create(&grant, &fa).unwrap();
    let callback = DkgCompletionCallback::new(
        fedi_decentralized_service_manifold_guardian::DkgCompletionCallbackInput {
            callback_url: "http://127.0.0.1:3000/hooks/transfer/secret".into(),
            idempotency_key: "import-callback".into(),
        },
    )
    .unwrap();
    let admission = fleet
        .db
        .admit_transfer(&signed, Some(&callback))
        .await
        .unwrap()
        .unwrap();
    let validated = crate::transfer_native::validate_material(
        &config.process,
        package.clone(),
        grant.federation_id.clone(),
        config.guardian_config_validator.clone(),
    )
    .await
    .unwrap();
    // Acceptance follows the durable install: the guardian is on disk first.
    let data = seat_data_dir(&config.process, facts.seat_no);
    crate::backup::write_restored_seat_dir(&data, &package.archive, &package.archive.digest())
        .await
        .unwrap();
    assert!(
        fleet
            .db
            .accept_transfer(
                &seat_id,
                &admission.binding,
                &package.keys,
                &validated.invite,
            )
            .await
            .unwrap()
    );
    // Idempotent repair must hydrate imported auth before Seat::start; the
    // accepted import is a formed seat from its installation on.
    fleet
        .create_seat(make_input(), commitment(145), refusal_commitment(145))
        .await
        .unwrap();
    assert!(matches!(
        fleet.seat_by_id(&seat_id).unwrap().report().await.unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running { .. },
            ..
        }
    ));
    let keys = crate::transfer_native::load_effective_keys(&fleet.db, &fleet.identity, &facts)
        .await
        .unwrap();
    // The admin password is this host's derived one; the Iroh identity is the
    // imported guardian's, from the accepted row rather than the files.
    assert_eq!(
        keys.api_auth,
        fleet.identity.derive_seat_keys(&seat_id).api_auth
    );
    assert!(keys.preserve_guardian_identity);
    assert_eq!(keys.iroh_api.public(), package.keys.iroh_api.public());
    assert_eq!(keys.iroh_p2p.public(), package.keys.iroh_p2p.public());
    assert_eq!(
        fleet
            .db
            .deliverable_completion_callbacks()
            .await
            .unwrap()
            .len(),
        1,
        "acceptance completes the import; its callback is due like a formed seat's"
    );
    fleet.shutdown().await;
    drop(fleet);

    // Daemon reconstruction starts the imported guardian like a formed seat.
    let reopened = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .seat_by_id(&seat_id)
            .unwrap()
            .report()
            .await
            .unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running { .. },
            ..
        }
    ));
    reopened.shutdown().await;
    drop(reopened);
    tokio::fs::remove_dir_all(&data).await.unwrap();
    // An imported seat whose files are gone is data loss, like a native one:
    // its keys come from the row, so startup still opens, and nothing spawns.
    let reopened = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .seat_by_id(&seat_id)
            .unwrap()
            .report()
            .await
            .unwrap(),
        SeatReport::Active {
            phase: SeatPhase::DataLoss { .. },
            ..
        }
    ));
    assert!(matches!(
        telemetry_state(&reopened, &seat_id),
        GuardianTelemetrySeatState::DataLoss { .. }
    ));
    reopened.shutdown().await;
    drop(reopened);
    crate::backup::write_restored_seat_dir(&data, &package.archive, &package.archive.digest())
        .await
        .unwrap();
    let db = Db::open(temp.path()).await.unwrap();
    db.record_formed(&seat_id, &validated.invite).await.unwrap();
    assert_eq!(
        db.deliverable_completion_callbacks().await.unwrap().len(),
        1
    );
    drop(db);

    // A later transfer's removal tombstone supersedes imported provenance.
    // Guardian bytes may be gone; neither startup nor replay may demand them.
    let reopened = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    reopened.shutdown().await;
    drop(reopened);
    let db = Db::open(temp.path()).await.unwrap();
    db.record_formed(&seat_id, &validated.invite).await.unwrap();
    assert!(db.retire_for_transfer(&seat_id).await.unwrap());
    assert!(db.record_transfer_removal(&seat_id).await.unwrap());
    tokio::fs::remove_dir_all(&data).await.unwrap();
    let reopened = Fleet::open(db.clone(), config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let seat = reopened.seats.write().unwrap().remove(&seat_id).unwrap();
    seat.stop().await;
    reopened
        .create_seat(make_input(), commitment(145), refusal_commitment(145))
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .seat_by_id(&seat_id)
            .unwrap()
            .report()
            .await
            .unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Transfer {
                status: TransferStatus::Removed
            },
            ..
        }
    ));
    reopened.shutdown().await;
}

#[tokio::test]
async fn availability_is_bounded_by_the_remaining_lifetime_port_grid() {
    let temp = TempDir::new().unwrap();
    // Exactly two complete four-port blocks remain: 65528 and 65532.
    let fleet = open_fleet(
        config(&temp, 3, PortBase::new(65_528).unwrap()).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    assert_eq!(fleet.available_slots().await, 2);

    let (_, first_id) = create_free_seat(&fleet, 31).await;
    assert_eq!(fleet.available_slots().await, 1);
    assert!(fleet.decommission_seat(&first_id).await.unwrap());
    assert_eq!(
        fleet.available_slots().await,
        1,
        "decommission frees a live slot but never its historical port block"
    );

    let (_, second_id) = create_free_seat(&fleet, 32).await;
    assert_eq!(fleet.available_slots().await, 0);
    assert!(fleet.decommission_seat(&second_id).await.unwrap());
    assert_eq!(
        fleet.available_slots().await,
        0,
        "port exhaustion keeps availability at zero after every live slot is freed"
    );

    let mut stale = current_input(&fleet, 33, far_future(), 0, 0).await;
    let mut stale_epoch = *stale.quote_terms.offer_epoch.as_bytes();
    stale_epoch[0] ^= 1;
    stale.quote_terms.offer_epoch = OfferEpoch::from_bytes(stale_epoch);
    let refusal = fleet
        .create_seat(stale, commitment(33), |reason, refund| {
            assert_eq!(reason, RefusalReason::OfferChanged);
            assert!(refund.is_none());
            Ok(raw_commitment(vec![33], 33))
        })
        .await
        .unwrap();
    assert_eq!(refusal, raw_commitment(vec![33], 33));
    fleet.shutdown().await;
}

#[tokio::test]
async fn accepted_paid_quote_cannot_become_a_refund_after_restart() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let accepted = fleet
        .create_seat(
            current_input(&fleet, 5, far_future(), 1_000, 5).await,
            commitment(5),
            refusal_commitment(5),
        )
        .await
        .unwrap();
    let _seat_id = committed_seat_id(&accepted);
    fleet.shutdown().await;
    drop(fleet);

    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let replay = reopened
        .create_seat(
            // A fresh allocation decision would now refuse for capacity;
            // the durable by-quote acceptance must win instead.
            current_input(&reopened, 5, far_future(), 1_000, 9).await,
            commitment(5),
            |_, _| panic!("accepted quote must not enter refund ledger"),
        )
        .await
        .unwrap();
    assert_eq!(replay.as_parts().0, accepted.as_parts().0);
    assert_eq!(reopened.db.list_seats().await.unwrap().len(), 1);
    reopened.shutdown().await;
}

/// Advertisement discovery follows the operator's offer, not payment-policy or
/// process-local wallet readiness.
#[tokio::test]
async fn advertisement_eligibility_changes_wake_publication_without_waiting_for_the_wallet() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 1, reserved_port_base(1)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    let host = FleetNostrHost::new(
        fleet.clone(),
        "endpoint".to_owned(),
        "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"
            .parse()
            .unwrap(),
    );

    assert!(
        !fleet.availability_snapshot().await.accepting_seats,
        "an MG that is not selling advertises nothing"
    );
    assert!(host.advertisement().await.is_none());

    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    tokio::time::timeout(EVENTUALLY, host.advertisement_changed())
        .await
        .expect("an offer change wakes advertisement publication");
    assert!(
        fleet.availability_snapshot().await.accepting_seats,
        "a give-away needs no wallet"
    );
    assert!(host.advertisement().await.is_some());

    fleet.set_offered_price(Some(Msats(1))).await.unwrap();
    tokio::time::timeout(EVENTUALLY, host.advertisement_changed())
        .await
        .expect("a price change wakes advertisement publication");
    assert!(
        fleet.availability_snapshot().await.accepting_seats,
        "a priced offer is discoverable before payment runtime preparation"
    );
    assert!(host.advertisement().await.is_some());
    fleet.shutdown().await;
}

/// The advertisement reports the uptime scores the latest readiness run
/// compared, and none before a run has recorded them.
#[tokio::test]
async fn advertisement_reports_the_compared_uptime_scores() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 1, reserved_port_base(1)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    let host = FleetNostrHost::new(
        fleet.clone(),
        "endpoint".to_owned(),
        "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"
            .parse()
            .unwrap(),
    );
    assert_eq!(host.advertisement().await.expect("selling").uptime, None);

    let mut compared = readiness(true);
    compared.uptime_comparison = Some(UptimeComparison {
        scores: UptimePermille {
            day: 998,
            week: 991,
            month: 964,
        },
        minimums: UptimePermille {
            day: 900,
            week: 950,
            month: 960,
        },
        wait_secs: UptimeWaitSecs {
            day: 0,
            week: 0,
            month: 0,
        },
    });
    fleet.set_seat_readiness(compared).await.unwrap();
    assert_eq!(
        host.advertisement().await.expect("selling").uptime,
        Some(UptimePermille {
            day: 998,
            week: 991,
            month: 964,
        }),
        "the scores, not the minimums, in their own windows",
    );
    fleet.shutdown().await;
}

/// The records with this message of the safe journal in `directory`, oldest
/// first.
fn journaled(directory: &std::path::Path, message: &str) -> Vec<serde_json::Value> {
    let mut segments = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect::<Vec<_>>();
    segments.sort();
    segments
        .iter()
        .flat_map(|path| {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>()
        })
        .filter(|record| record["fields"]["message"] == message)
        .collect()
}

/// The runtime-limit task carries the publication's data per seat into the
/// limit the operator's data budget makes, and falls back to the default
/// 65 GB when a later publication drops the figure.
#[tokio::test]
async fn runtime_limits_divide_the_data_budget_by_the_published_data_per_seat() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 20, reserved_port_base(20)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let policy = |field: &str| {
        fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
            format!(
                r#"{{"version":1,"fman_version":"0.1.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations"{field}}}"#
            )
            .as_bytes(),
        )
        .unwrap().features().clone()
    };
    fleet
        .set_monthly_data_budget(MonthlyDataBudget::Gb(
            std::num::NonZeroU32::new(180).unwrap(),
        ))
        .await
        .unwrap();
    let (publish, policies) =
        tokio::sync::watch::channel(Some(policy(r#","seat_monthly_data_gb":60"#)));
    let task = crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), policies, None, None)
        .await
        .unwrap();
    let data_max_seats = || async { fleet.availability_snapshot().await.limits.data_max_seats() };
    let wait_for = |seats: u32, why: &'static str| {
        let data_max_seats = &data_max_seats;
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while data_max_seats().await != Some(seats) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(why);
        }
    };

    wait_for(3, "180 GB covers three published 60 GB seats").await;
    publish.send_replace(Some(policy("")));
    wait_for(
        2,
        "without the figure, 180 GB covers two default 65 GB seats",
    )
    .await;
    task.abort();
    fleet.shutdown().await;
}

/// Every advertisement cycle journals capacity, even without publication.
#[tokio::test]
async fn advertisement_cycle_shares_seat_capacity() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let journal = TempDir::new().unwrap();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(safe_tracing::layer(journal.path()).unwrap()),
    );
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 3, reserved_port_base(3)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    let host = FleetNostrHost::new(
        fleet.clone(),
        "endpoint".to_owned(),
        "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"
            .parse()
            .unwrap(),
    );

    create_free_seat(&fleet, 1).await;
    fleet
        .db
        .record_cpu_capacity(&crate::cpu_capacity::CpuCapacity {
            benchmark_version: crate::cpu_capacity::BENCHMARK_VERSION,
            cpu_count: std::num::NonZeroU32::new(4).unwrap(),
            cpu_model: "Test CPU".to_owned(),
            iterations_per_sec: 2_600,
            single_core_iterations_per_sec: 700,
        })
        .await
        .unwrap();
    fleet
        .update_seats_config(crate::db::SeatsConfigUpdate {
            policy_max_seats: Some(2),
            cpu_max_seats: Some(Some(3)),
            disk_max_seats: Some(Some(5)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(host.advertisement().await.is_some());
    fleet.set_max_seats(Some(1)).await.unwrap();
    fleet
        .set_monthly_data_budget(MonthlyDataBudget::Gb(
            std::num::NonZeroU32::new(179).unwrap(),
        ))
        .await
        .unwrap();
    assert!(host.advertisement().await.is_none());

    fleet.shutdown().await;
    // Dropping the subscriber flushes the journal.
    drop(guard);

    let records = journaled(journal.path(), SEAT_CAPACITY_EVENT);
    for record in &records {
        // The collector keeps only records whose timestamp parses as RFC 3339.
        humantime::parse_rfc3339(record["timestamp"].as_str().unwrap()).unwrap();
    }
    let fields = records
        .iter()
        .map(|record| record["fields"].clone())
        .collect::<Vec<_>>();
    let shared = |max: u32, budget: &str, available: u32, accepting: bool| {
        serde_json::json!({
            "message": SEAT_CAPACITY_EVENT,
            "safe_to_share": true,
            "mg_version": env!("CARGO_PKG_VERSION"),
            "max_seats": max,
            // Until the first memory sample the limit assumes 4 seats.
            "memory_max_seats": 4,
            "policy_max_seats": 2,
            "cpu_max_seats": 3,
            "cpu_count": 4,
            "cpu_iterations_per_sec": 2_600,
            "cpu_single_core_iterations_per_sec": 700,
            "disk_max_seats": 5,
            // A fresh store has unlocked the default start of 3 seats.
            "unlock_max_seats": 3,
            // A token, so the collector tells no cap from no answer.
            "monthly_data_budget": budget,
            "available_seats": available,
            "accepting_seats": accepting,
        })
    };
    assert_eq!(
        fields,
        [shared(3, "not_set", 1, true), shared(1, "179", 0, false)]
    );
    // The journaled fields decode as the telemetry collector reads them.
    let decoded = fields
        .into_iter()
        .map(|fields| serde_json::from_value::<SeatCapacityEvent>(fields).unwrap())
        .collect::<Vec<_>>();
    let capacity = |max_seats, budget, available_seats, accepting_seats| SeatCapacityEvent {
        available_seats,
        accepting_seats,
        max_seats: Some(max_seats),
        memory_max_seats: Some(4),
        policy_max_seats: Some(2),
        cpu_max_seats: Some(3),
        cpu_count: Some(4),
        cpu_iterations_per_sec: Some(2_600),
        cpu_single_core_iterations_per_sec: Some(700),
        disk_max_seats: Some(5),
        unlock_max_seats: Some(3),
        monthly_data_budget: Some(budget),
        mg_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
    };
    assert_eq!(
        decoded,
        [
            capacity(3, MonthlyDataBudget::NotSet, 1, true),
            capacity(
                1,
                MonthlyDataBudget::Gb(std::num::NonZeroU32::new(179).unwrap()),
                0,
                false
            )
        ]
    );
}

/// A setup-payment publication with a per-seat CPU budget, or without one.
fn cpu_budget_policy(
    budget: Option<u32>,
) -> Option<fedi_decentralized_domain::AdmittedFeaturePolicy> {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
    });
    if let Some(budget) = budget {
        content["seat_cpu_iterations_per_sec"] = serde_json::json!(budget);
    }
    Some(
        fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
            content.to_string().as_bytes(),
        )
        .expect("test policy parses")
        .features()
        .clone(),
    )
}

/// Wait until the stored CPU seat limit is `expected`.
async fn cpu_limit_becomes(fleet: &Fleet, expected: Option<u32>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fleet.availability_snapshot().await.limits.cpu_max_seats != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("the CPU seat limit did not become {expected:?}");
    });
}

#[tokio::test]
async fn runtime_seat_limits_divide_the_total_iterations_by_the_published_budget() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    // The single-worker rate divides to 1 seat, so a limit from it fails.
    let cpu = crate::cpu_capacity::CpuCapacity {
        benchmark_version: crate::cpu_capacity::BENCHMARK_VERSION,
        cpu_count: std::num::NonZeroU32::new(5).unwrap(),
        cpu_model: "Test CPU".to_owned(),
        iterations_per_sec: 4_000,
        single_core_iterations_per_sec: 800,
    };
    let (policy, receiver) = tokio::sync::watch::channel(cpu_budget_policy(Some(500)));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, Some(cpu), None)
            .await
            .unwrap();
    cpu_limit_becomes(&fleet, Some(8)).await;
    // A newer publication without a budget lifts the limit.
    policy.send_replace(cpu_budget_policy(None));
    cpu_limit_becomes(&fleet, None).await;
    limits.abort();

    // Without a measurement a budget sets no limit either: it clears one that
    // is stored.
    fleet
        .update_seats_config(crate::db::SeatsConfigUpdate {
            cpu_max_seats: Some(Some(3)),
            ..Default::default()
        })
        .await
        .unwrap();
    cpu_limit_becomes(&fleet, Some(3)).await;
    let (_policy, receiver) = tokio::sync::watch::channel(cpu_budget_policy(Some(500)));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, None)
            .await
            .unwrap();
    cpu_limit_becomes(&fleet, None).await;
    limits.abort();
    fleet.shutdown().await;
}

async fn disk_limit_becomes(fleet: &Fleet, expected: Option<u32>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fleet.availability_snapshot().await.limits.disk_max_seats != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("the disk seat limit did not become {expected:?}");
    });
}

#[tokio::test]
async fn runtime_seat_limits_divide_the_data_filesystem_by_the_published_disk_figure() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let policy = |figure: Option<(&str, u32)>| {
        let mut content = serde_json::json!({
            "version": 1,
            "fman_version": "0.1.0",
            "federations": [],
            "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
        });
        if let Some((field, figure)) = figure {
            content[field] = serde_json::json!(figure);
        }
        Some(
            fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
                content.to_string().as_bytes(),
            )
            .expect("test policy parses")
            .features()
            .clone(),
        )
    };
    // A 1 TB drive's ext4 size: 12 seats at the default 80 GB, 6 at 160 GB.
    let ext4 = crate::seat_capacity::DataFilesystem {
        kind: crate::seat_capacity::FilesystemKind::Known("ext4"),
        bytes: 984_000_000_000,
    };
    let (publish, receiver) = tokio::sync::watch::channel(policy(Some(("seat_disk_gb", 160))));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, Some(ext4))
            .await
            .unwrap();
    disk_limit_becomes(&fleet, Some(6)).await;
    publish.send_replace(policy(None));
    disk_limit_becomes(&fleet, Some(12)).await;
    limits.abort();

    // The same size on btrfs takes the btrfs figure, which defaults to 160 GB
    // whatever the general one says, and which a publication can move.
    let btrfs = crate::seat_capacity::DataFilesystem {
        kind: crate::seat_capacity::FilesystemKind::BTRFS,
        ..ext4
    };
    let (publish, receiver) = tokio::sync::watch::channel(policy(Some(("seat_disk_gb", 40))));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, Some(btrfs))
            .await
            .unwrap();
    disk_limit_becomes(&fleet, Some(6)).await;
    publish.send_replace(policy(Some(("seat_disk_gb_btrfs", 240))));
    disk_limit_becomes(&fleet, Some(4)).await;
    limits.abort();

    // Without a measurement there is no disk limit: it clears a stored one.
    let (_publish, receiver) = tokio::sync::watch::channel(policy(Some(("seat_disk_gb", 160))));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, None)
            .await
            .unwrap();
    disk_limit_becomes(&fleet, None).await;
    limits.abort();
    fleet.shutdown().await;
}

/// A feature policy with `fields` beside the required ones.
fn unlock_policy(
    fields: serde_json::Value,
) -> Option<fedi_decentralized_domain::AdmittedFeaturePolicy> {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
    });
    content
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    Some(
        fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
            content.to_string().as_bytes(),
        )
        .expect("test policy parses")
        .features()
        .clone(),
    )
}

async fn unlock_limit_becomes(fleet: &Fleet, expected: u32) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fleet.availability_snapshot().await.limits.unlock_max_seats != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("the unlock seat limit did not become {expected}");
    });
}

/// The unlock limit follows the publication's figures over the stored clock:
/// absent figures take the default 3 and 3 a week, while a published rate of
/// 0 holds the MG at its start.
#[tokio::test]
async fn runtime_seat_limits_unlock_the_published_rate_each_week() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let policy = unlock_policy;
    // The clock started two weeks and an hour ago, with no seat.
    let started_at_ms = crate::db::now_ms() - (2 * 7 * 24 + 1) * 60 * 60 * 1000;
    sqlx::query("UPDATE offer_state SET seat_unlock_started_at_ms = ? WHERE id = 1")
        .bind(started_at_ms)
        .execute(fleet.db.pool())
        .await
        .unwrap();

    let weeks = 2;

    // Without a publication: 3 + 3 a week. The clock trusts any time here, so
    // the backdated start stands.
    let (publish, receiver) = tokio::sync::watch::channel(None);
    let limits = crate::seat_capacity::start_with_credible_time(
        fleet.clone(),
        receiver,
        None,
        None,
        std::time::SystemTime::UNIX_EPOCH,
    )
    .await
    .unwrap();
    unlock_limit_becomes(&fleet, 3 + 3 * weeks).await;
    publish.send_replace(policy(serde_json::json!({"seat_unlock_start_seats": 5})));
    unlock_limit_becomes(&fleet, 5 + 3 * weeks).await;
    publish.send_replace(policy(serde_json::json!({"seat_unlock_per_week": 2})));
    unlock_limit_becomes(&fleet, 3 + 2 * weeks).await;
    publish.send_replace(policy(serde_json::json!({"seat_unlock_start_seats": 256})));
    unlock_limit_becomes(&fleet, 256 + 3 * weeks).await;
    publish.send_replace(policy(serde_json::json!({
        "seat_unlock_start_seats": 5,
        "seat_unlock_per_week": 0,
    })));
    unlock_limit_becomes(&fleet, 5).await;
    limits.abort();
    fleet.shutdown().await;
}

/// The retained publication's unlock limit is written before the limits
/// start returns, so the daemon, which awaits it before serving seat RPCs,
/// settles no quote from before the upgrade under the migration's default.
#[tokio::test]
async fn runtime_seat_limits_apply_the_retained_policy_before_returning() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    // A fresh store has unlocked 3 seats; a quote holds this epoch.
    let quoted = fleet.db.offer_epoch().await.unwrap();
    assert!(fleet.availability_snapshot().await.available_seats > 0);

    let (_publish, receiver) = tokio::sync::watch::channel(unlock_policy(
        serde_json::json!({"seat_unlock_start_seats": 0}),
    ));
    let limits =
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, None)
            .await
            .unwrap();
    // Nothing else may write the limits from here on.
    limits.abort();

    let snapshot = fleet.availability_snapshot().await;
    assert_eq!(
        (snapshot.limits.unlock_max_seats, snapshot.available_seats),
        (0, 0)
    );
    // Taking the last slot retired the quoted epoch, so that quote is refused.
    assert_ne!(fleet.db.offer_epoch().await.unwrap(), quoted);
    fleet.shutdown().await;
}

/// A first limits write that does not commit fails the start, so the
/// daemon does not serve seats under the migration's default allowance.
#[tokio::test]
async fn runtime_seat_limits_fail_to_start_without_a_first_write() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_limits BEFORE UPDATE OF unlock_max_seats ON offer_state \
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .execute(fleet.db.pool())
    .await
    .unwrap();
    let (_publish, receiver) = tokio::sync::watch::channel(unlock_policy(
        serde_json::json!({"seat_unlock_start_seats": 0}),
    ));
    assert!(
        crate::seat_capacity::start_runtime_seat_limits(fleet.clone(), receiver, None, None)
            .await
            .is_err()
    );
    fleet.shutdown().await;
}

/// When the restarted start does not commit, the old start still counts no
/// week: a 1970 start does not unlock the whole ramp.
#[tokio::test]
async fn an_unlock_clock_that_cannot_restart_counts_no_week() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    sqlx::raw_sql(
        "UPDATE offer_state SET seat_unlock_started_at_ms = 1000, seat_unlock_base_seats = 2 \
         WHERE id = 1; \
         CREATE TRIGGER refuse_restart BEFORE UPDATE OF seat_unlock_started_at_ms \
         ON offer_state BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .execute(fleet.db.pool())
    .await
    .unwrap();
    let (_publish, receiver) = tokio::sync::watch::channel(None);
    let limits = crate::seat_capacity::start_with_credible_time(
        fleet.clone(),
        receiver,
        None,
        None,
        std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60),
    )
    .await
    .unwrap();
    limits.abort();
    assert_eq!(
        fleet.availability_snapshot().await.limits.unlock_max_seats,
        5
    );
    assert_eq!(
        fleet.db.seat_unlock_clock().await.unwrap().started_at,
        std::time::UNIX_EPOCH + Duration::from_secs(1)
    );
    fleet.shutdown().await;
}

/// An unlock clock that started while the host's clock was wrong starts
/// again once the clock is credible, with the same seats: a late install
/// whose clock read 1970 gets its initial allowance, not 56 years of weeks,
/// and keeps it across a restart.
#[tokio::test]
async fn an_unlock_clock_started_before_credible_time_starts_again() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 12, reserved_port_base(12)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    sqlx::query(
        "UPDATE offer_state SET seat_unlock_started_at_ms = 1000, seat_unlock_base_seats = 2 \
         WHERE id = 1",
    )
    .execute(fleet.db.pool())
    .await
    .unwrap();
    let credible_from = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    // Stored in whole milliseconds.
    let before =
        std::time::UNIX_EPOCH + Duration::from_millis(crate::db::now_ms().try_into().unwrap());
    for _restart in 0..2 {
        let (_publish, receiver) = tokio::sync::watch::channel(None);
        let limits = crate::seat_capacity::start_with_credible_time(
            fleet.clone(),
            receiver,
            None,
            None,
            credible_from,
        )
        .await
        .unwrap();
        limits.abort();
        assert_eq!(
            fleet.availability_snapshot().await.limits.unlock_max_seats,
            5
        );
        let clock = fleet.db.seat_unlock_clock().await.unwrap();
        assert_eq!(clock.base_seats, 2);
        assert!(clock.started_at >= before);
    }
    // A start recorded at a credible time stays.
    let started_at_ms = crate::db::now_ms() - 3 * 7 * 24 * 60 * 60 * 1000;
    sqlx::query("UPDATE offer_state SET seat_unlock_started_at_ms = ? WHERE id = 1")
        .bind(started_at_ms)
        .execute(fleet.db.pool())
        .await
        .unwrap();
    let (_publish, receiver) = tokio::sync::watch::channel(None);
    let limits = crate::seat_capacity::start_with_credible_time(
        fleet.clone(),
        receiver,
        None,
        None,
        std::time::SystemTime::now() - Duration::from_secs(365 * 24 * 60 * 60),
    )
    .await
    .unwrap();
    limits.abort();
    assert_eq!(
        fleet.availability_snapshot().await.limits.unlock_max_seats,
        2 + 3 + 9
    );
    fleet.shutdown().await;
}

/// A readiness report whose Bitcoin check passes or fails.
fn readiness(ready: bool) -> ReadinessReport {
    ReadinessReport {
        checked_at_ms: 1,
        relay: ReadinessOutcome::Pass,
        discovery: ReadinessOutcome::NotApplicable,
        bitcoin: if ready {
            ReadinessOutcome::Pass
        } else {
            ReadinessOutcome::BitcoinSyncing
        },
        version: ReadinessOutcome::NotApplicable,
        pressure: ReadinessOutcome::NotApplicable,
        host_pressure: None,
        max_host_pressure: None,
        ordering_latency: ReadinessOutcome::NotApplicable,
        ordering_latency_6h_ms: None,
        max_ordering_latency_6h_ms: None,
        uptime: ReadinessOutcome::Pass,
        uptime_comparison: None,
        uptime_history_wait_secs: 0,
    }
}

/// The ordering latency readings of the running seats, as a test sets them
/// before each run.
#[derive(Clone, Default)]
struct SeatReadings(Arc<std::sync::Mutex<Vec<SeatReading>>>);

type SeatReading = (SeatId, Option<crate::ordering_latency::OrderingTotals>);

impl SeatReadings {
    /// Running seats with these cumulative `(sum seconds, count)` totals.
    fn set(&self, totals: &[(u8, f64, f64)]) {
        *self.0.lock().unwrap() = totals
            .iter()
            .map(|&(byte, sum_secs, count)| {
                (
                    SeatId::new(hex::encode([byte; 32])).unwrap(),
                    Some(crate::ordering_latency::OrderingTotals { sum_secs, count }),
                )
            })
            .collect();
    }
}

#[async_trait::async_trait]
impl crate::seat_readiness::OrderingLatencySource for SeatReadings {
    async fn read(&mut self) -> Vec<SeatReading> {
        self.0.lock().unwrap().clone()
    }
}

/// The verdict is durable: a restart keeps a ready MG selling under the
/// same quotes, and keeps a failing one closed, before any run completes.
#[tokio::test]
async fn readiness_verdict_survives_restart() {
    let temp = TempDir::new().unwrap();
    let ports = reserved_port_base(2);
    let fleet = open_fleet(config(&temp, 2, ports).await, Arc::new(NoWallet))
        .await
        .unwrap();
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    let quoted = fleet.quote_offer().await.expect("a ready fleet quotes");
    fleet.shutdown().await;
    drop(fleet);

    let fleet = open_fleet(config(&temp, 2, ports).await, Arc::new(NoWallet))
        .await
        .unwrap();
    assert_eq!(fleet.seat_readiness(), None);
    assert!(fleet.availability_snapshot().await.accepting_seats);
    assert_eq!(
        fleet.quote_offer().await.map(|offer| offer.epoch),
        Some(quoted.epoch),
        "a restart alone refuses no quote"
    );
    fleet.set_seat_readiness(readiness(false)).await.unwrap();
    fleet.shutdown().await;
    drop(fleet);

    let fleet = open_fleet(config(&temp, 2, ports).await, Arc::new(NoWallet))
        .await
        .unwrap();
    assert!(!fleet.availability_snapshot().await.accepting_seats);
    assert!(fleet.quote_offer().await.is_none());
    assert_ne!(fleet.db.offer_epoch().await.unwrap(), quoted.epoch);
    fleet.shutdown().await;
}

/// Uptime scores are durable, start at the first up slot, a low one closes
/// admission, and slots no daemon recorded count as down in every window.
#[tokio::test]
async fn uptime_survives_restart_and_counts_unrecorded_slots_down() {
    let temp = TempDir::new().unwrap();
    let ports = reserved_port_base(2);
    let slot = |n: u64| {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000 + n * UPTIME_SLOT_SECS)
    };
    let fleet = open_fleet(config(&temp, 2, ports).await, Arc::new(NoWallet))
        .await
        .unwrap();
    assert_eq!(
        fleet.uptime().await.unwrap(),
        None,
        "a new MG has no history"
    );
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    let mut low = readiness(true);
    low.uptime = ReadinessOutcome::MonthUptimeLow;
    fleet.set_seat_readiness(low).await.unwrap();
    assert!(!fleet.availability_snapshot().await.accepting_seats);
    // Setup before the first up slot does not count.
    assert_eq!(
        fleet.record_uptime_slot(slot(0), false, 0).await.unwrap(),
        None
    );
    // It starts at 95% at the first up slot.
    let started = fleet
        .record_uptime_slot(slot(1), true, 0)
        .await
        .unwrap()
        .unwrap()
        .scores;
    assert!((0.95..0.951).contains(&started.week), "{started:?}");
    fleet.shutdown().await;
    drop(fleet);

    let fleet = open_fleet(config(&temp, 2, ports).await, Arc::new(NoWallet))
        .await
        .unwrap();
    // A day passes unrecorded; the slot after it is up.
    let day = 24 * 60 * 60 / UPTIME_SLOT_SECS;
    let history = fleet
        .record_uptime_slot(slot(1 + day), true, 0)
        .await
        .unwrap()
        .unwrap();
    let scores = history.scores;
    for (score, start, days) in [
        (scores.day, started.day, 1.0f64),
        (scores.week, started.week, 7.0),
        (scores.month, started.month, 30.0),
    ] {
        assert!(
            (score - start * (-1.0 / days).exp()).abs() < 2e-2,
            "{scores:?}"
        );
    }
    assert_eq!(fleet.uptime().await.unwrap(), Some(history));
    fleet.shutdown().await;
}

/// Recording a slot while other writes commit never fails: a failed record
/// would read as zero uptime and close a healthy MG.
#[tokio::test]
async fn uptime_records_alongside_concurrent_writes() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 2, reserved_port_base(2)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let start = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
    let mut tasks = Vec::new();
    for n in 0..50u64 {
        let recorder = fleet.clone();
        tasks.push(tokio::spawn(async move {
            recorder
                .record_uptime_slot(
                    start + std::time::Duration::from_secs(n * UPTIME_SLOT_SECS),
                    true,
                    0,
                )
                .await
                .map(|_| ())
        }));
        let writer = fleet.clone();
        tasks.push(tokio::spawn(async move {
            writer.set_offered_price(Some(Msats(n))).await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    fleet.shutdown().await;
}

/// A failed readiness check withdraws discovery and quoting, and refuses
/// quotes already issued instead of admitting a seat this MG may not serve.
#[tokio::test]
async fn readiness_gates_new_seats_and_refuses_outstanding_quotes() {
    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 2, reserved_port_base(2)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let host = FleetNostrHost::new(
        fleet.clone(),
        "endpoint".to_owned(),
        "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"
            .parse()
            .unwrap(),
    );
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    assert!(
        !fleet.availability_snapshot().await.accepting_seats,
        "a fleet sells nothing before its first readiness check passes"
    );
    assert!(host.advertisement().await.is_none());
    assert!(fleet.quote_offer().await.is_none());
    assert_eq!(fleet.seat_readiness(), None);

    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    assert_eq!(fleet.seat_readiness(), Some(readiness(true)));
    tokio::time::timeout(EVENTUALLY, host.advertisement_changed())
        .await
        .expect("passing readiness wakes advertisement publication");
    assert!(fleet.availability_snapshot().await.accepting_seats);
    assert!(host.advertisement().await.is_some());
    let quoted = fleet.quote_offer().await.expect("a ready fleet quotes");

    let epoch = fleet.db.offer_epoch().await.unwrap();
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    assert_eq!(
        fleet.db.offer_epoch().await.unwrap(),
        epoch,
        "an unchanged verdict keeps quotes in flight valid"
    );

    fleet.set_seat_readiness(readiness(false)).await.unwrap();
    assert_eq!(fleet.seat_readiness(), Some(readiness(false)));
    tokio::time::timeout(EVENTUALLY, host.advertisement_changed())
        .await
        .expect("failing readiness wakes advertisement publication");
    assert!(!fleet.availability_snapshot().await.accepting_seats);
    assert!(host.advertisement().await.is_none());
    assert!(fleet.quote_offer().await.is_none());
    let refusal = fleet
        .create_seat(
            input(quoted.epoch, 66, far_future(), 0, 0),
            commitment(66),
            |reason, refund| {
                assert_eq!(reason, RefusalReason::OfferChanged);
                assert!(refund.is_none());
                Ok(raw_commitment(vec![66], 66))
            },
        )
        .await
        .unwrap();
    assert_eq!(refusal, raw_commitment(vec![66], 66));
    assert!(fleet.db.list_seats().await.unwrap().is_empty());

    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    assert!(fleet.availability_snapshot().await.accepting_seats);
    let (_, seat_id) = create_free_seat(&fleet, 67).await;
    assert!(fleet.seat_by_id(&seat_id).is_some());
    fleet.shutdown().await;
}

/// The readiness worker follows the setup-payment policy's minimum release
/// and maximum pressures: raising the minimum above this release, or a
/// maximum below the host's CPU, IO or memory pressure average, stops
/// discovery and quoting at the next run, and undoing either restores them. The MG still serves its
/// seats meanwhile, so every one of those runs records an up uptime slot.
#[tokio::test]
async fn the_readiness_worker_follows_the_policy_gates_and_keeps_uptime_up() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::host_pressure::{HostPressure, PressurePermille};
    use crate::seat_readiness::{ReadinessProbe, run};
    use fedi_decentralized_domain::{AdmittedSetupPaymentFederations, MaxPressurePercent};

    /// Passing prerequisites, one run per step the test allows, each run in
    /// the next uptime slot.
    struct SteppedProbe {
        slot: Arc<AtomicU64>,
        steps: tokio::sync::mpsc::Receiver<()>,
    }

    #[async_trait::async_trait]
    impl ReadinessProbe for SteppedProbe {
        async fn probe(&mut self) -> ReadinessReport {
            if self.steps.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
            ReadinessReport {
                checked_at_ms: self.slot.fetch_add(1, Ordering::SeqCst) + 1,
                ..readiness(true)
            }
        }
    }

    let temp = TempDir::new().unwrap();
    let fleet = Arc::new(
        open_fleet(
            config(&temp, 2, reserved_port_base(2)).await,
            Arc::new(NoWallet),
        )
        .await
        .unwrap(),
    );
    let host = FleetNostrHost::new(
        fleet.clone(),
        "endpoint".to_owned(),
        "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9"
            .parse()
            .unwrap(),
    );
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();

    let policy = |min_mg_version: Option<&str>, pressure: Option<MaxPressure>| {
        let mut field = min_mg_version
            .map(|version| format!(r#","min_mg_version":"{version}""#))
            .unwrap_or_default();
        if let Some(max) = pressure {
            field.push_str(&pressure_policy_field(max));
        }
        AdmittedSetupPaymentFederations::parse(
            format!(
                r#"{{"version":1,"fman_version":"999.0.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations"{field}}}"#
            )
            .as_bytes(),
        )
        .unwrap().features().clone()
    };
    let first_slot = 3_000_000;
    let slot = Arc::new(AtomicU64::new(first_slot));
    let clock = {
        let slot = slot.clone();
        move || {
            std::time::UNIX_EPOCH
                + Duration::from_secs(slot.load(Ordering::SeqCst) * UPTIME_SLOT_SECS)
        }
    };
    // History at 8% CPU, 3% IO and 20% memory pressure, and readings that go
    // on at the same rates, so every average stays at those shares.
    let origin = clock() - Duration::from_secs(25 * 60 * 60);
    seed_pressure(&fleet, 8, origin, clock()).await;
    let read_pressure = {
        let clock = clock.clone();
        move || Ok(pressure_totals(8, origin, clock()))
    };
    let (step, steps) = tokio::sync::mpsc::channel(1);
    let (publish, policies) = tokio::sync::watch::channel(None);
    let worker = tokio::spawn(run(
        SteppedProbe {
            slot: slot.clone(),
            steps,
        },
        fleet.clone(),
        policies,
        clock,
        Some(read_pressure),
        None::<SeatReadings>,
    ));

    let this = env!("CARGO_PKG_VERSION");
    let mut previous_day_score = None;
    let calm = (50, 50);
    use ReadinessOutcome::{HalfWeekPressureHigh, Pass, SixHourPressureHigh};
    for (run_index, (min_mg_version, max_pressure, pressure)) in [
        // Without a policy maximum the defaults apply, which 8%, 3% and 20%
        // pass.
        (None, None, Pass),
        (Some("999.0.0"), None, Pass),
        (Some(this), None, Pass),
        (Some("999.0.0"), None, Pass),
        (Some("0.0.1"), None, Pass),
        (Some("999.0.0"), None, Pass),
        (None, None, Pass),
        // One window over its maximum, every other one calm.
        (None, Some(((7, 50), calm, calm)), SixHourPressureHigh),
        (None, Some(((50, 7), calm, calm)), HalfWeekPressureHigh),
        // An average equal to its maximum is within it.
        (None, Some(((8, 8), calm, calm)), Pass),
        (None, Some((calm, (2, 50), calm)), SixHourPressureHigh),
        (None, Some((calm, (50, 2), calm)), HalfWeekPressureHigh),
        (None, Some((calm, (3, 3), calm)), Pass),
        (None, Some((calm, calm, (19, 50))), SixHourPressureHigh),
        (None, Some((calm, calm, (50, 19))), HalfWeekPressureHigh),
        (None, Some((calm, calm, (20, 20))), Pass),
        (None, Some(((7, 50), calm, calm)), SixHourPressureHigh),
        // No hold: dropping the maximum passes at once.
        (None, None, Pass),
    ]
    .into_iter()
    .enumerate()
    {
        let advertised = pressure == Pass && min_mg_version != Some("999.0.0");
        // Each policy ends the worker's wait, and the step lets one run go.
        if run_index > 0 {
            publish.send_replace(Some(policy(min_mg_version, max_pressure)));
        }
        step.send(()).await.unwrap();
        let checked = first_slot + run_index as u64 + 1;
        // The report is visible before its verdict is stored, so wait for
        // both this run's report and its verdict.
        tokio::time::timeout(Duration::from_secs(10), async {
            while fleet.seat_readiness().map(|report| report.checked_at_ms) != Some(checked)
                || fleet.ready_for_new_seats().await != advertised
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{min_mg_version:?}: the run's verdict was not applied"));
        let report = fleet.seat_readiness().unwrap();
        assert_eq!(
            report.pressure, pressure,
            "{min_mg_version:?} {max_pressure:?}"
        );
        assert_eq!(
            report.host_pressure,
            Some(HostPressure {
                cpu: PressurePermille {
                    six_hours: 80,
                    three_and_a_half_days: 80,
                },
                io: PressurePermille {
                    six_hours: 30,
                    three_and_a_half_days: 30,
                },
                memory: PressurePermille {
                    six_hours: 200,
                    three_and_a_half_days: 200,
                },
            })
        );
        assert_eq!(
            report.max_host_pressure,
            Some(HostPressure::from(
                max_pressure.map_or_else(MaxPressurePercent::default, domain_max)
            ))
        );
        assert_eq!(
            host.advertisement().await.is_some(),
            advertised,
            "{min_mg_version:?}"
        );
        assert_eq!(
            fleet.quote_offer().await.is_some(),
            advertised,
            "{min_mg_version:?}"
        );
        // An up slot raises the persisted score; a down one would lower it.
        let day = fleet.uptime().await.unwrap().unwrap().scores.day;
        if let Some(previous) = previous_day_score {
            assert!(day > previous, "{min_mg_version:?}: {day} after {previous}");
        }
        previous_day_score = Some(day);
    }
    worker.abort();
    fleet.shutdown().await;
}

/// A required uptime history keeps a new MG from advertising and quoting
/// until it is long enough, while guardian codes still quote, and the wait is
/// not a failure the operator has to act on. Without the requirement the same
/// MG sells at once.
#[tokio::test]
async fn the_readiness_worker_waits_out_a_required_uptime_history() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::seat_readiness::{ReadinessProbe, run};
    use fedi_decentralized_domain::AdmittedSetupPaymentFederations;

    /// Passing prerequisites, one run per step, each in the next slot.
    struct SteppedProbe {
        slot: Arc<AtomicU64>,
        steps: tokio::sync::mpsc::Receiver<()>,
    }

    #[async_trait::async_trait]
    impl ReadinessProbe for SteppedProbe {
        async fn probe(&mut self) -> ReadinessReport {
            if self.steps.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
            ReadinessReport {
                checked_at_ms: self.slot.fetch_add(1, Ordering::SeqCst) + 1,
                ..readiness(true)
            }
        }
    }

    let policy = |days: u32| {
        AdmittedSetupPaymentFederations::parse(
            format!(
                r#"{{"version":1,"fman_version":"999.0.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations","min_uptime_history_days":{days}}}"#
            )
            .as_bytes(),
        )
        .unwrap()
        .features()
        .clone()
    };
    for days in [0, 1] {
        let temp = TempDir::new().unwrap();
        let fleet = Arc::new(
            open_fleet(
                config(&temp, 2, reserved_port_base(2)).await,
                Arc::new(NoWallet),
            )
            .await
            .unwrap(),
        );
        fleet.set_offered_price(Some(Msats(0))).await.unwrap();
        let first_slot = 3_000_000;
        let slot = Arc::new(AtomicU64::new(first_slot));
        let clock = {
            let slot = slot.clone();
            move || {
                std::time::UNIX_EPOCH
                    + Duration::from_secs(slot.load(Ordering::SeqCst) * UPTIME_SLOT_SECS)
            }
        };
        let (step, steps) = tokio::sync::mpsc::channel(1);
        let (publish, policies) = tokio::sync::watch::channel(Some(policy(days)));
        let worker = tokio::spawn(run(
            SteppedProbe {
                slot: slot.clone(),
                steps,
            },
            fleet.clone(),
            policies,
            clock,
            None::<fn() -> anyhow::Result<crate::host_pressure::PressureTotals>>,
            None::<SeatReadings>,
        ));
        // A day is 144 slots.
        let day = 24 * 60 * 60 / UPTIME_SLOT_SECS;
        for run_index in 1..=day + 1 {
            // Publishing again ends the worker's wait, and the step lets one
            // run go.
            if run_index > 1 {
                publish.send_replace(Some(policy(days)));
            }
            step.send(()).await.unwrap();
            let checked = first_slot + run_index;
            tokio::time::timeout(Duration::from_secs(10), async {
                while fleet.seat_readiness().map(|report| report.checked_at_ms) != Some(checked) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the run's report was applied");
            let report = fleet.seat_readiness().unwrap();
            // The first run's slot is the history's first, so run `n` has
            // `n` slots of it.
            let measured = run_index * UPTIME_SLOT_SECS;
            let waiting = days == 1 && measured < 24 * 60 * 60;
            let expected = if waiting {
                ReadinessOutcome::UptimeHistoryShort
            } else {
                ReadinessOutcome::Pass
            };
            if [1, day - 1, day, day + 1].contains(&run_index) {
                assert_eq!(report.uptime, expected, "{days} days, run {run_index}");
                assert_eq!(
                    report.uptime_history_wait_secs,
                    if waiting { 24 * 60 * 60 - measured } else { 0 },
                    "{days} days, run {run_index}"
                );
                assert_eq!(report.only_waiting_for_uptime_history(), waiting);
                assert!(
                    fleet.attention_reasons(None).await.unwrap().is_empty(),
                    "{days} days, run {run_index}"
                );
                // The verdict is stored after the report is visible.
                tokio::time::timeout(Duration::from_secs(10), async {
                    while fleet.ready_for_new_seats().await == waiting {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the run's verdict was stored");
                assert_eq!(fleet.quote_offer().await.is_some(), !waiting);
                assert!(
                    fleet.seat_grant_quote_epoch().await.is_some(),
                    "guardian codes quote either way"
                );
            }
        }
        worker.abort();
        fleet.shutdown().await;
    }
}

/// A daemon holds new seats back before it serves anything when the retained
/// policy requires a longer uptime history than this MG has, even if it was
/// ready before, and changes nothing without a requirement or once the
/// history is long enough.
#[tokio::test]
async fn a_retained_history_requirement_closes_a_young_mg_before_serving() {
    use fedi_decentralized_domain::AdmittedSetupPaymentFederations;

    let policy = |days: u32| {
        AdmittedSetupPaymentFederations::parse(
            format!(
                r#"{{"version":1,"fman_version":"999.0.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations","min_uptime_history_days":{days}}}"#
            )
            .as_bytes(),
        )
        .unwrap()
        .features()
        .clone()
    };
    let at = |slot: u64| std::time::UNIX_EPOCH + Duration::from_secs(slot * UPTIME_SLOT_SECS);
    let day = 24 * 60 * 60 / UPTIME_SLOT_SECS;
    let always = |_: u64| true;
    // Down for all of the first day after the first slot, then up.
    let day_one_down = move |n: u64| n == 1 || n > 1 + day;
    // (policy days, slots of history recorded without a requirement, which
    // of them were up): whether the MG stays ready.
    let cases: [(Option<u32>, u64, &dyn Fn(u64) -> bool, bool); 7] = [
        (None, 1, &always, true),
        (Some(0), 1, &always, true),
        (Some(1), 0, &always, false),
        (Some(1), 1, &always, false),
        (Some(1), day, &always, true),
        (Some(7), 7 * day, &always, true),
        // Long enough, but under the week minimum once judged on what it
        // measured rather than on the head start it was recorded with.
        (Some(7), 7 * day, &day_one_down, false),
    ];
    for (days, history_slots, up, stays_ready) in cases {
        let temp = TempDir::new().unwrap();
        let fleet = Arc::new(
            open_fleet(
                config(&temp, 2, reserved_port_base(2)).await,
                Arc::new(NoWallet),
            )
            .await
            .unwrap(),
        );
        fleet.set_offered_price(Some(Msats(0))).await.unwrap();
        for n in 1..=history_slots {
            fleet
                .record_uptime_slot(at(999 + n), up(n), 0)
                .await
                .unwrap();
        }
        fleet.set_seat_readiness(readiness(true)).await.unwrap();
        assert!(fleet.quote_offer().await.is_some());
        let (_publish, policies) = tokio::sync::watch::channel(days.map(policy));
        fleet.bind_feature_policy(policies);

        fleet
            .hold_new_seats_for_uptime_history(at(999 + history_slots))
            .await
            .unwrap();
        let case = format!("{days:?} days, {history_slots} slots");
        assert_eq!(fleet.ready_for_new_seats().await, stays_ready, "{case}");
        assert_eq!(fleet.quote_offer().await.is_some(), stays_ready, "{case}");
        assert!(fleet.seat_grant_quote_epoch().await.is_some(), "{case}");
        fleet.shutdown().await;
    }

    // Scores an earlier release kept, last recorded in slot 5000: an
    // identity already 7 days old then keeps selling through a restart
    // within that slot, but not after it, when the time it was stopped is
    // still to be counted, nor when it was younger.
    let old = 5000 * UPTIME_SLOT_SECS - 7 * 24 * 60 * 60;
    for (created_secs, now_slot, stays_ready) in [
        (old, 5000, true),
        (old, 5001, false),
        (old + 1, 5000, false),
    ] {
        let temp = TempDir::new().unwrap();
        let fleet = Arc::new(
            open_fleet(
                config(&temp, 2, reserved_port_base(2)).await,
                Arc::new(NoWallet),
            )
            .await
            .unwrap(),
        );
        fleet.set_offered_price(Some(Msats(0))).await.unwrap();
        let pool = fleet.db().pool();
        sqlx::query("UPDATE identity SET created_at_ms = ?")
            .bind(i64::try_from(created_secs * 1000).unwrap())
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO uptime (id, day, week, month, slot, history) \
             VALUES (1, 0.99, 0.97, 0.96, 5000, 'upgrade_pending')",
        )
        .execute(pool)
        .await
        .unwrap();
        fleet.set_seat_readiness(readiness(true)).await.unwrap();
        let epoch = fleet.seat_grant_quote_epoch().await;
        let (_publish, policies) = tokio::sync::watch::channel(Some(policy(7)));
        fleet.bind_feature_policy(policies);

        fleet
            .hold_new_seats_for_uptime_history(at(now_slot))
            .await
            .unwrap();
        let case = format!("created {created_secs}, slot {now_slot}");
        assert_eq!(fleet.ready_for_new_seats().await, stays_ready, "{case}");
        assert_eq!(fleet.quote_offer().await.is_some(), stays_ready, "{case}");
        if stays_ready {
            assert_eq!(fleet.seat_grant_quote_epoch().await, epoch, "{case}");
        }
        fleet.shutdown().await;
    }
}

/// The ordering latency check: it does not apply without running seats, nor
/// to running seats until one orders items over an interval; the median seat
/// decides, so one slow seat does not close the MG; a slow median closes it
/// to new seats while every slot stays up; and the average survives a
/// restart, which leaves the seats' baselines to start again.
#[tokio::test]
async fn the_ordering_latency_check_closes_new_seats_without_costing_uptime() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use ReadinessOutcome::{NotApplicable, OrderingLatencyHigh, Pass};

    use crate::host_pressure::PressureTotals;
    use crate::ordering_latency::MAX_ORDERING_LATENCY_MS;
    use crate::seat_readiness::{ReadinessProbe, run};

    /// Passing prerequisites, one run per step, each in the next slot.
    struct SteppedProbe {
        slot: Arc<AtomicU64>,
        steps: tokio::sync::mpsc::Receiver<()>,
    }

    #[async_trait::async_trait]
    impl ReadinessProbe for SteppedProbe {
        async fn probe(&mut self) -> ReadinessReport {
            if self.steps.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
            ReadinessReport {
                checked_at_ms: self.slot.fetch_add(1, Ordering::SeqCst) + 1,
                ..readiness(true)
            }
        }
    }

    let temp = TempDir::new().unwrap();
    let config = config(&temp, 2, reserved_port_base(2)).await;
    let open = || async {
        let fleet = Arc::new(
            open_fleet(config.clone(), Arc::new(NoWallet))
                .await
                .unwrap(),
        );
        fleet.set_offered_price(Some(Msats(0))).await.unwrap();
        fleet
    };
    let slot = Arc::new(AtomicU64::new(3_000_000));
    let clock = {
        let slot = slot.clone();
        move || {
            std::time::UNIX_EPOCH
                + Duration::from_secs(slot.load(Ordering::SeqCst) * UPTIME_SLOT_SECS)
        }
    };
    let readings = SeatReadings::default();
    let start = |fleet: Arc<Fleet>| {
        let (step, steps) = tokio::sync::mpsc::channel(1);
        let (publish, policies) = tokio::sync::watch::channel(None);
        let worker = tokio::spawn(run(
            SteppedProbe {
                slot: slot.clone(),
                steps,
            },
            fleet,
            policies,
            clock.clone(),
            None::<fn() -> anyhow::Result<PressureTotals>>,
            Some(readings.clone()),
        ));
        ((step, publish), worker)
    };
    /// Let one run go and return its report once its verdict is stored.
    async fn step(
        fleet: &Fleet,
        (step, publish): &(
            tokio::sync::mpsc::Sender<()>,
            tokio::sync::watch::Sender<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>>,
        ),
        slot: &AtomicU64,
    ) -> ReadinessReport {
        let checked = slot.load(Ordering::SeqCst) + 1;
        // A policy change ends the worker's wait for the next slot.
        publish.send_replace(None);
        step.send(()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(report) = fleet.seat_readiness()
                    && report.checked_at_ms == checked
                    && fleet.ready_for_new_seats().await == report.ready()
                {
                    break report;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run's verdict is stored")
    }

    let fleet = open().await;
    let (stepper, worker) = start(fleet.clone());
    let day_score = async |fleet: &Fleet| {
        fleet
            .uptime()
            .await
            .unwrap()
            .map_or(UptimeScores::START.day, |uptime| uptime.scores.day)
    };
    let mut day = day_score(&fleet).await;
    let mut run_once = async |totals: &[(u8, f64, f64)]| {
        readings.set(totals);
        let report = step(&fleet, &stepper, &slot).await;
        // Every run's slot is up, whatever the ordering latency check says.
        assert!(report.prerequisites_passed());
        let after = day_score(&fleet).await;
        assert!(after > day, "{after} after {day}");
        day = after;
        assert_eq!(fleet.ready_for_new_seats().await, report.ready());
        report
    };

    // No running seat: nothing to measure.
    let idle = run_once(&[]).await;
    assert_eq!(
        (
            idle.ordering_latency,
            idle.ordering_latency_6h_ms,
            idle.max_ordering_latency_6h_ms
        ),
        (NotApplicable, None, None)
    );
    assert!(idle.ready());

    // Running seats with no history: their first readings are baselines,
    // and seats whose federations order nothing never give an interval.
    // Neither closes the MG.
    for _ in 0..2 {
        let unmeasured = run_once(&[(1, 0.0, 0.0), (2, 0.0, 0.0), (3, 0.0, 0.0)]).await;
        assert_eq!(
            (
                unmeasured.ordering_latency,
                unmeasured.ordering_latency_6h_ms,
                unmeasured.max_ordering_latency_6h_ms
            ),
            (NotApplicable, None, Some(MAX_ORDERING_LATENCY_MS))
        );
        assert!(unmeasured.ready());
    }

    // Two seats at 1 s and one at 40 s: the median, 1 s, passes.
    let healthy = run_once(&[(1, 10.0, 10.0), (2, 10.0, 10.0), (3, 400.0, 10.0)]).await;
    assert_eq!(
        (healthy.ordering_latency, healthy.ordering_latency_6h_ms),
        (Pass, Some(1000))
    );
    assert!(healthy.ready());

    // Every seat at 40 s for the next 10 minutes. The two equal intervals
    // weigh 1 and 1 - g against each other, g = 1 - e^(-10 min / 6 h):
    // 1 s + 39 s / (2 - g), about 20.8 s.
    let slow = run_once(&[(1, 410.0, 20.0), (2, 410.0, 20.0), (3, 800.0, 20.0)]).await;
    let gain = 1.0 - (-(UPTIME_SLOT_SECS as f64) / (6.0 * 3600.0)).exp();
    let expected = ((1.0 + 39.0 / (2.0 - gain)) * 1000.0).round() as u32;
    assert_eq!(
        (slow.ordering_latency, slow.ordering_latency_6h_ms),
        (OrderingLatencyHigh, Some(expected))
    );
    assert!(!slow.ready());
    assert!(!fleet.ready_for_new_seats().await);
    worker.abort();
    fleet.shutdown().await;
    drop(fleet);

    // After a restart the seats' first readings are baselines again, and the
    // stored average decides.
    let fleet = open().await;
    let (stepper, worker) = start(fleet.clone());
    readings.set(&[(1, 0.0, 0.0), (2, 0.0, 0.0), (3, 0.0, 0.0)]);
    let restarted = step(&fleet, &stepper, &slot).await;
    assert_eq!(
        (restarted.ordering_latency, restarted.ordering_latency_6h_ms),
        (OrderingLatencyHigh, Some(expected))
    );
    assert!(restarted.prerequisites_passed());
    assert!(!fleet.ready_for_new_seats().await);
    worker.abort();
    fleet.shutdown().await;
}

/// The pressure history is durable: a restart keeps the averages and the
/// last reading, so the interval across a quick restart is measured; a
/// cgroup recreated by the restart starts its counters again, which leaves
/// the stored averages intact.
#[tokio::test]
async fn the_pressure_history_survives_restart() {
    use crate::host_pressure::PressureTotals;
    use crate::seat_readiness::{ReadinessProbe, run};
    use fedi_decentralized_domain::AdmittedSetupPaymentFederations;

    /// Passing prerequisites, one run, then no more.
    struct OnceProbe(bool);

    #[async_trait::async_trait]
    impl ReadinessProbe for OnceProbe {
        async fn probe(&mut self) -> ReadinessReport {
            if std::mem::replace(&mut self.0, true) {
                std::future::pending::<()>().await;
            }
            readiness(true)
        }
    }

    let policy = |max: MaxPressure| {
        AdmittedSetupPaymentFederations::parse(
            format!(
                r#"{{"version":1,"fman_version":"999.0.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations"{}}}"#,
                pressure_policy_field(max)
            )
            .as_bytes(),
        )
        .unwrap().features().clone()
    };
    /// One run under `policy` at `now`, reading `reading`, then its report.
    async fn one_run(
        fleet: &Arc<Fleet>,
        policy: fedi_decentralized_domain::AdmittedFeaturePolicy,
        now: std::time::SystemTime,
        reading: anyhow::Result<PressureTotals>,
    ) -> ReadinessReport {
        let (_publish, policies) = tokio::sync::watch::channel(Some(policy));
        let reading = std::sync::Mutex::new(Some(reading));
        let worker = tokio::spawn(run(
            OnceProbe(false),
            fleet.clone(),
            policies,
            move || now,
            Some(move || reading.lock().unwrap().take().expect("one run reads once")),
            None::<SeatReadings>,
        ));
        let report = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                // Each fleet here is freshly opened, so it has no report
                // before this run's.
                if let Some(report) = fleet.seat_readiness() {
                    break report;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run completes");
        // The report is visible before its verdict is stored; wait for both.
        tokio::time::timeout(Duration::from_secs(10), async {
            while fleet.ready_for_new_seats().await != report.ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run's verdict is stored");
        worker.abort();
        report
    }

    let temp = TempDir::new().unwrap();
    let config = config(&temp, 2, reserved_port_base(2)).await;
    let start = std::time::SystemTime::now();
    let origin = start - Duration::from_secs(25 * 60 * 60);
    let minutes = |n: u64| Duration::from_secs(n * 60);
    let calm = (50, 50);
    let defaults = ((15, 10), (25, 15), (70, 70));
    let open = || async {
        Arc::new(
            open_fleet(config.clone(), Arc::new(NoWallet))
                .await
                .unwrap(),
        )
    };

    // A fresh install has no interval yet and does not sell.
    let fleet = open().await;
    let fresh = one_run(
        &fleet,
        policy(defaults),
        start - minutes(10),
        Ok(pressure_totals(12, origin, start - minutes(10))),
    )
    .await;
    assert_eq!(fresh.pressure, ReadinessOutcome::HostPressureMeasuring);
    assert_eq!(fresh.host_pressure, None);
    fleet.shutdown().await;
    drop(fleet);

    // After a restart the stored reading measures the interval across it,
    // which seeds the averages at 12%: under the 15% 6-hour maximum, over
    // the 10% 3.5-day one.
    let fleet = open().await;
    let seeded = one_run(
        &fleet,
        policy(defaults),
        start,
        Ok(pressure_totals(12, origin, start)),
    )
    .await;
    assert_eq!(seeded.pressure, ReadinessOutcome::HalfWeekPressureHigh);
    assert!(!fleet.ready_for_new_seats().await);
    fleet.shutdown().await;
    drop(fleet);

    // The recreated cgroup's counters went back to zero: the averages stay.
    let fleet = open().await;
    let reset = one_run(
        &fleet,
        policy(defaults),
        start + minutes(10),
        Ok(PressureTotals {
            cpu_us: 1,
            io_us: 1,
            memory_us: 1,
        }),
    )
    .await;
    assert_eq!(reset.pressure, ReadinessOutcome::HalfWeekPressureHigh);
    let averages = reset.host_pressure.unwrap();
    assert_eq!(
        (averages.cpu.six_hours, averages.cpu.three_and_a_half_days),
        (120, 120)
    );
    fleet.shutdown().await;
    drop(fleet);

    // Counters that cannot be read fail the check.
    let fleet = open().await;
    let unreadable = one_run(
        &fleet,
        policy(defaults),
        start + minutes(20),
        Err(anyhow::anyhow!("no cgroup pressure")),
    )
    .await;
    assert_eq!(
        unreadable.pressure,
        ReadinessOutcome::HostPressureUnavailable
    );
    assert_eq!(unreadable.host_pressure, None);
    assert!(!fleet.ready_for_new_seats().await);
    fleet.shutdown().await;
    drop(fleet);

    // 20 idle minutes after the reset reading. The averages carry only the
    // one 10-minute interval at 12% so far, so the idle interval, twice as
    // long, brings each to about a third of 12%: with gains g = 1 - e^(-t/tau)
    // and weight w = 1 - e^(-10/tau), 12% * (1 - g20 / (w * (1 - g20) + g20)),
    // 3.9% for 6 hours and 4.0% for 3.5 days. This needs the stored weight:
    // an uncorrected average would still be near 12%.
    let fleet = open().await;
    let reopened = one_run(
        &fleet,
        policy(defaults),
        start + minutes(30),
        Ok(PressureTotals {
            cpu_us: 2,
            io_us: 2,
            memory_us: 2,
        }),
    )
    .await;
    assert_eq!(reopened.pressure, ReadinessOutcome::Pass);
    let averages = reopened.host_pressure.unwrap();
    assert_eq!(
        (averages.cpu.six_hours, averages.cpu.three_and_a_half_days),
        (39, 40)
    );
    assert!(fleet.ready_for_new_seats().await);
    fleet.shutdown().await;
}

/// CPU, IO and memory `(6h, 3.5d)` maximum pressures, in percent.
type MaxPressure = ((u8, u8), (u8, u8), (u8, u8));

fn domain_max(
    ((cpu_6h, cpu_3_5d), (io_6h, io_3_5d), (memory_6h, memory_3_5d)): MaxPressure,
) -> fedi_decentralized_domain::MaxPressurePercent {
    use fedi_decentralized_domain::{MaxPressurePercent, MaxPressureWindows};
    MaxPressurePercent {
        cpu: MaxPressureWindows {
            six_hours: cpu_6h,
            three_and_a_half_days: cpu_3_5d,
        },
        io: MaxPressureWindows {
            six_hours: io_6h,
            three_and_a_half_days: io_3_5d,
        },
        memory: MaxPressureWindows {
            six_hours: memory_6h,
            three_and_a_half_days: memory_3_5d,
        },
    }
}

/// The setup-payment policy field setting `max`, with its leading comma.
fn pressure_policy_field(max: MaxPressure) -> String {
    format!(
        r#","max_pressure_percent":{}"#,
        serde_json::to_string(&domain_max(max)).unwrap()
    )
}

/// The counters of a cgroup that has stalled `cpu_percent` of the time on CPU,
/// 3% on IO and 20% on memory since `origin`.
fn pressure_totals(
    cpu_percent: u64,
    origin: std::time::SystemTime,
    at: std::time::SystemTime,
) -> crate::host_pressure::PressureTotals {
    let elapsed_us = u64::try_from(at.duration_since(origin).unwrap().as_micros()).unwrap();
    crate::host_pressure::PressureTotals {
        cpu_us: elapsed_us * cpu_percent / 100,
        io_us: elapsed_us * 3 / 100,
        memory_us: elapsed_us * 20 / 100,
    }
}

/// Record two [`pressure_totals`] readings 10 minutes apart, the later one
/// 10 minutes before `end`: one measured interval, which seeds every average
/// with its shares.
async fn seed_pressure(
    fleet: &Fleet,
    cpu_percent: u64,
    origin: std::time::SystemTime,
    end: std::time::SystemTime,
) {
    let slot = Duration::from_secs(10 * 60);
    for at in [end - 2 * slot, end - slot] {
        fleet
            .record_host_pressure(Some(crate::host_pressure::PressureSample {
                at,
                totals: pressure_totals(cpu_percent, origin, at),
            }))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_fleet_refuses_a_different_environment_after_restart() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    fleet.shutdown().await;
    drop(fleet);

    let mut production = config;
    production.manifold_environment =
        fedi_decentralized_manifold_environment::ManifoldEnvironment::Production;
    let error = match open_fleet(production, Arc::new(NoWallet)).await {
        Ok(_) => panic!("a data root must not change Manifold environments"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("bound to the development"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_nonzero_price_is_refused_without_a_setup_payment_publisher() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.setup_payments_configured = false;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();

    fleet
        .set_offered_price(Some(Msats(1)))
        .await
        .expect_err("a priced seat could never be paid for in this environment");
    // Not selling, and giving seats away, remain expressible.
    fleet.set_offered_price(Some(Msats(0))).await.unwrap();
    fleet.set_offered_price(None).await.unwrap();
    fleet.shutdown().await;
}

#[tokio::test]
async fn operator_settings_are_database_owned_and_persisted() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    fleet.set_seat_readiness(readiness(true)).await.unwrap();
    let price = Msats(10_000_000);
    let advertised_plan = Plan::InfiniteBestEffort {
        price_msats: price.0,
    };
    let federation_id = FederationId("test-payment-federation".to_owned());
    fleet.set_offered_price(Some(price)).await.unwrap();
    fleet
        .db
        .replace_setup_payment_policy(r#"{"event":1}"#, std::slice::from_ref(&federation_id))
        .await
        .unwrap();

    let availability = fleet.availability_snapshot().await;
    assert!(
        availability.accepting_seats,
        "membership gates a priced offer"
    );
    // The stored offer is a price, so the advertised plan is rebuilt from it:
    // advertisement and quote cannot disagree about what is being sold.
    assert_eq!(availability.plans, vec![advertised_plan.clone()]);
    fleet.shutdown().await;
    drop(fleet);

    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let settings = reopened.operator_settings().await;
    assert_eq!(settings.plans(), vec![advertised_plan.clone()]);
    assert_eq!(settings.payment_federations, vec![federation_id.clone()]);

    // The database is the source of truth for every reader.
    reopened.db.set_offered_price(None).await.unwrap();
    reopened
        .db
        .replace_setup_payment_policy(r#"{"event":2}"#, &[])
        .await
        .unwrap();
    let changed = reopened.operator_settings().await;
    assert_eq!(changed.plans(), vec![]);
    assert!(changed.payment_federations.is_empty());
    reopened.shutdown().await;
}

#[tokio::test]
async fn unformed_idle_seat_keeps_a_parked_child() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    config.respawn.max_backoff = Duration::from_millis(20);
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 130).await;
    dkg_code(&fleet, &fa_id, &seat_id, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(spawner.spawn_count(), 1);
    assert!(
        matches!(
            fleet.seat_by_id(&seat_id).unwrap().report().await.unwrap(),
            SeatReport::Active {
                phase: SeatPhase::Created,
                health: SeatHealth::Unavailable
            }
        ),
        "minting a stateless guardian code does not create a phase"
    );

    fleet.shutdown().await;
}

#[tokio::test]
async fn guardian_code_name_is_stable_and_seat_distinct() {
    use fedimint_core::base32::{self, FEDIMINT_PREFIX};
    use fedimint_core::setup_code::PeerSetupCode;

    let temp = TempDir::new().unwrap();
    let fleet = open_fleet(
        config(&temp, 2, reserved_port_base(2)).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    let (first_fa, first_seat) = create_free_seat(&fleet, 138).await;
    let (second_fa, second_seat) = create_free_seat(&fleet, 139).await;

    let first = dkg_code(&fleet, &first_fa, &first_seat, None)
        .await
        .unwrap();
    assert_eq!(
        dkg_code(&fleet, &first_fa, &first_seat, None)
            .await
            .unwrap(),
        first,
    );
    let second = dkg_code(&fleet, &second_fa, &second_seat, None)
        .await
        .unwrap();
    let setup = |code: GuardianCode| {
        base32::decode_prefixed::<PeerSetupCode>(FEDIMINT_PREFIX, &code.0).unwrap()
    };
    let first_name = setup(first).name;
    let second_name = setup(second).name;

    assert_eq!(first_name, format!("fm-{}", &first_seat.to_string()[..8]));
    assert_eq!(second_name, format!("fm-{}", &second_seat.to_string()[..8]));
    assert_ne!(first_name, second_name);

    fleet.shutdown().await;
}

#[tokio::test]
async fn ceremony_child_failure_respawns_a_parked_child() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    config.respawn.max_backoff = Duration::from_millis(20);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![vec![
        FakeDkgStep::Crash,
    ]]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 131).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    assert!(matches!(
        start_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::Internal(_))
    ));
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement starts retained inputs without FA");
    assert_eq!(spawner.spawn_count(), 2, "a failed ceremony is replaced");

    fleet.shutdown().await;
}

async fn assert_terminal_start_cleans_session(step: FakeDkgStep, quote: u8) {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![vec![step], vec![]]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, quote).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    assert!(start_dkg(&fleet, &fa_id, &seat_id, &codes).await.is_err());
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.spawn_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("terminal start outcome replaces the child");

    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement retries without FA");
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while !matches!(
            fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
            SeatReport::Active {
                phase: SeatPhase::DkgInProgress,
                ..
            }
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement acknowledges DKG");
    fleet.shutdown().await;
}

#[tokio::test]
async fn every_terminal_start_outcome_leaves_a_clean_retry_slot() {
    assert_terminal_start_cleans_session(
        FakeDkgStep::Message(ChildMessage::ParamsRejected {
            reason: "invalid params".to_owned(),
        }),
        133,
    )
    .await;
    assert_terminal_start_cleans_session(
        FakeDkgStep::Message(ChildMessage::DkgFailed {
            reason: "local DKG failure".to_owned(),
        }),
        134,
    )
    .await;
    assert_terminal_start_cleans_session(FakeDkgStep::Crash, 135).await;
}

#[tokio::test]
async fn acknowledged_dkg_failure_clears_the_session_before_replacement() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let journal = TempDir::new().unwrap();
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(safe_tracing::layer(journal.path()).unwrap()),
    );
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![
            FakeDkgStep::Message(ChildMessage::DkgStarted {}),
            FakeDkgStep::Message(ChildMessage::DkgFailed {
                reason: "failure after acknowledgement".to_owned(),
            }),
        ],
        vec![],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 136).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    start_dkg(&fleet, &fa_id, &seat_id, &codes)
        .await
        .expect("the child acknowledges before its later DKG failure");
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.spawn_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed acknowledged ceremony is replaced");
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement retries without FA");
    fleet.shutdown().await;
    // Dropping the subscriber flushes the journal.
    drop(guard);

    let failures = journaled(journal.path(), "driven DKG failure was observed");
    let [failure] = failures.as_slice() else {
        panic!("expected one journaled DKG failure: {failures:?}");
    };
    assert_eq!(
        failure["fields"],
        serde_json::json!({
            "message": "driven DKG failure was observed",
            "safe_to_share": true,
            "seat_id": seat_id.to_string(),
            "stage": "dkg_failed",
        }),
        "the child's own reason stays local"
    );
}

#[tokio::test]
async fn daemon_reopen_replays_validated_codes_without_fa_and_preserves_identity() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 140).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    assert!(fleet.db.dkg_inputs(&seat_id).await.unwrap().is_none());
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    assert_eq!(spawner.request_count(), 1);
    let stored = fleet.db.dkg_inputs(&seat_id).await.unwrap().unwrap();
    assert_eq!(stored.len(), codes.len());
    assert_eq!(
        stored
            .iter()
            .map(|code| &code.0)
            .collect::<std::collections::BTreeSet<_>>(),
        codes.iter().map(|code| &code.0).collect()
    );
    fleet.shutdown().await;
    drop(fleet);

    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reopened fleet automatically starts DKG");
    assert_eq!(reopened.seat_by_id(&seat_id).unwrap().facts().fa_id, fa_id);
    assert_eq!(
        reopened.db.dkg_inputs(&seat_id).await.unwrap(),
        Some(stored)
    );
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while !matches!(
            reopened
                .seat_by_id(&seat_id)
                .unwrap()
                .cached_report_for_test(),
            SeatReport::Active {
                phase: SeatPhase::DkgInProgress,
                ..
            }
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replacement acknowledged DKG");
    let requests = spawner.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0], requests[1],
        "replay preserves order and peer index"
    );
    assert_eq!(requests[0].1[usize::from(requests[0].0)], codes[0].0);
    assert!(matches!(
        reopened
            .seat_by_id(&seat_id)
            .unwrap()
            .cached_report_for_test(),
        SeatReport::Active {
            phase: SeatPhase::DkgInProgress,
            ..
        }
    ));
    reopened.shutdown().await;
}

#[tokio::test]
async fn explicit_restart_replaces_retained_inputs_without_changing_seat() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 141).await;
    let first = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &first).await.unwrap();
    let mut replacement = first.clone();
    replacement[1] = bare_dkg_code(endpoint_setup(7));
    assert_eq!(
        restart_dkg(&fleet, &fa_id, &seat_id, &replacement)
            .await
            .unwrap(),
        ServiceStatus::DkgInProcess
    );
    let stored = fleet.db.dkg_inputs(&seat_id).await.unwrap().unwrap();
    assert!(stored.contains(&replacement[1]));
    assert!(!stored.contains(&first[1]));
    fleet.shutdown().await;
    drop(fleet);
    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replays the replacement envelope");
    assert_eq!(reopened.seat_by_id(&seat_id).unwrap().facts().fa_id, fa_id);
    assert_eq!(
        reopened.db.dkg_inputs(&seat_id).await.unwrap(),
        Some(stored)
    );
    let requests = spawner.requests();
    assert_eq!(requests.len(), 3);
    assert_ne!(requests[0].1, requests[1].1);
    assert_eq!(requests[1], requests[2], "reopen uses replacement inputs");
    reopened.shutdown().await;
}

#[tokio::test]
async fn committed_inputs_replay_even_if_daemon_dies_before_sending_them() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 144).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    let canonical = DkgCodeSet::validate(&codes, FederationSize(7), &codes[0]).unwrap();
    fleet
        .db
        .record_dkg_inputs(&seat_id, &canonical, None)
        .await
        .unwrap();
    assert_eq!(spawner.request_count(), 0, "only the commit has happened");
    fleet.shutdown().await;
    drop(fleet);
    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("committed-but-unsent inputs replay");
    assert_eq!(spawner.requests()[0].1.len(), 7);
    reopened.shutdown().await;
}

#[tokio::test]
async fn invalid_retained_inputs_reap_child_and_recover_after_repair() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(50);
    config.respawn.max_backoff = Duration::from_millis(50);
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 142).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    fleet.shutdown().await;
    drop(fleet);

    let db = Db::open(temp.path()).await.unwrap();
    sqlx::query("UPDATE dkg_inputs SET guardian_codes = '{}' WHERE quote_id = ?")
        .bind(seat_id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    drop(db);
    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.spawn_count() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bad row did not strand the first replacement child");
    assert_eq!(
        spawner.request_count(),
        1,
        "invalid stored inputs were not sent"
    );
    let encoded =
        serde_json::to_string(&codes.iter().map(|code| &code.0).collect::<Vec<_>>()).unwrap();
    sqlx::query("UPDATE dkg_inputs SET guardian_codes = ? WHERE quote_id = ?")
        .bind(encoded)
        .bind(seat_id.as_bytes().as_slice())
        .execute(reopened.db.pool())
        .await
        .unwrap();
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.request_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("repaired row starts a later child");
    reopened.shutdown().await;
}

#[tokio::test]
async fn explicit_restart_preserves_parameter_rejection_error() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![],
        vec![FakeDkgStep::Message(ChildMessage::ParamsRejected {
            reason: "peer parameters refused".to_owned(),
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner);
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 143).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    assert!(
        matches!(restart_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::InvalidDkgInput(reason)) if reason == "peer parameters refused")
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn start_ack_timeout_reaps_and_replaces_the_child() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted(std::iter::once(vec![
        vec![FakeDkgStep::Hang],
    ])));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 131).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(12),
            start_dkg(&fleet, &fa_id, &seat_id, &codes)
        )
        .await
        .expect("start acknowledgement bound elapsed"),
        Err(SeatVerbError::Internal(_))
    ));
    tokio::time::timeout(BEFORE_START_TIMEOUT, async {
        while spawner.spawn_count() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out child is replaced");
    fleet.shutdown().await;
}

#[tokio::test]
async fn failed_child_stop_permanently_refuses_replacement_but_records_decommission() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![vec![
        FakeDkgStep::FailStop,
        FakeDkgStep::Message(ChildMessage::DkgStarted {}),
    ]]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 132).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    assert!(matches!(
        fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
        SeatReport::Active {
            phase: SeatPhase::DkgInProgress,
            health: SeatHealth::Healthy,
        }
    ));

    assert!(matches!(
        restart_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::Internal(_))
    ));
    assert!(matches!(
        fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
        SeatReport::Active {
            phase: SeatPhase::Created,
            health: SeatHealth::Unavailable,
        }
    ));
    assert!(matches!(
        restart_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::Internal(_))
    ));
    // The durable mark lands before the stop is attempted, so an unprovable
    // stop is reported to the caller while the seat stays terminal. The
    // operator's decision is recorded once; it is not lost to a child that
    // cannot be reaped.
    assert!(fleet.decommission_seat(&seat_id).await.is_err());
    assert_eq!(spawner.spawn_count(), 1);
    assert!(fleet.seat_by_id(&seat_id).unwrap().is_decommissioned());
    assert!(
        fleet
            .safe_event_journals()
            .contains(&SafeEventJournal::Seat {
                seat_id: seat_id.clone()
            }),
        "terminal seats retain their safe-event journal selector"
    );
    assert!(
        fleet
            .safe_event_journal_dir(&SafeEventJournal::Seat { seat_id })
            .is_some()
    );

    // Shutdown observes the same unproved slot but still closes the loop.
    fleet.shutdown().await;
}

#[tokio::test]
async fn driven_dkg_persists_config_before_a_later_child_death() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));
    config.respawn.initial_backoff = Duration::from_millis(10);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![
            FakeDkgStep::Message(ChildMessage::DkgStarted {}),
            FakeDkgStep::Message(ChildMessage::ConfigPersisted {
                invite_code: invite.0.clone(),
                api_url: "ws://127.0.0.1:1".to_owned(),
            }),
            FakeDkgStep::Crash,
        ],
        vec![FakeDkgStep::Message(ChildMessage::Hello {
            proto: PROTOCOL_VERSION,
            code_version: "fake-fedimintd".to_owned(),
            state: ChildState::AlreadyConfigured {
                invite_code: invite.0.clone(),
            },
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 122).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    for _ in 0..500 {
        if fleet
            .db
            .formed_federation_invite(&seat_id)
            .await
            .unwrap()
            .as_ref()
            == Some(&invite)
        {
            tokio::time::timeout(EVENTUALLY, async {
                while spawner.spawn_count() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("formed child respawns after capped backoff");
            assert!(matches!(
                fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
                SeatReport::Active {
                    phase: SeatPhase::Running { .. },
                    ..
                }
            ));
            fleet.shutdown().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("ConfigPersisted was not durably mirrored before the scripted crash");
}

#[tokio::test]
async fn configured_child_hello_repairs_missing_invite_without_status_request() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));
    config.process_spawner =
        SeatProcessSpawner::Fake(Arc::new(FakeSeatProcessSpawner::scripted([vec![vec![
            FakeDkgStep::Message(ChildMessage::Hello {
                proto: PROTOCOL_VERSION,
                code_version: "fake-fedimintd".to_owned(),
                state: ChildState::AlreadyConfigured {
                    invite_code: invite.0.clone(),
                },
            }),
        ]]])));
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_fa_id, seat_id) = create_free_seat(&fleet, 124).await;
    fleet.shutdown().await;
    drop(fleet);
    tokio::fs::create_dir_all(seat_data_dir(&config.process, SeatNo(0)))
        .await
        .unwrap();
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    for _ in 0..500 {
        if fleet
            .db
            .formed_federation_invite(&seat_id)
            .await
            .unwrap()
            .as_ref()
            == Some(&invite)
        {
            assert!(matches!(
                fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
                SeatReport::Active {
                    phase: SeatPhase::Running { .. },
                    ..
                }
            ));
            fleet.shutdown().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("AlreadyConfigured was not durably mirrored");
}

#[tokio::test]
async fn formed_seat_without_its_final_directory_reports_data_loss() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 125).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));
    fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    tokio::fs::remove_dir_all(seat_data_dir(&config.process, seat.facts().seat_no))
        .await
        .unwrap();
    fleet.shutdown().await;
    drop(fleet);

    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    assert_eq!(
        spawner.spawn_count(),
        1,
        "DataLoss retains its parked child"
    );

    assert!(matches!(
        seat.report().await.unwrap(),
        SeatReport::Active {
            phase: SeatPhase::DataLoss { invite_code },
            health: SeatHealth::Unavailable,
        } if invite_code == invite
    ));
    assert!(
        matches!(
            seat.cached_report_for_test(),
            SeatReport::Active {
                phase: SeatPhase::DataLoss { .. },
                ..
            }
        ),
        "the status timeout fallback preserves DataLoss"
    );
    assert!(matches!(
        start_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::DataLoss
        })
    ));
    assert!(matches!(
        seat.restart_dkg(&codes).await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::DataLoss
        })
    ));
    assert_eq!(
        spawner.spawn_count(),
        2,
        "a known-formed DataLoss seat keeps its child"
    );
    fleet.shutdown().await;
}

/// Decommission is a capacity decision, not a destruction of guardian
/// material. A federation may still depend on this seat's key shares, so the
/// final data directory outlives the terminal record.
#[tokio::test]
async fn decommission_retains_the_final_guardian_data_directory() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 133).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let data_dir = seat_data_dir(&config.process, seat.facts().seat_no);
    fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    assert!(tokio::fs::metadata(&data_dir).await.is_ok());

    fleet.decommission_seat(&seat_id).await.unwrap();

    assert!(fleet.seat_by_id(&seat_id).unwrap().is_decommissioned());
    assert!(
        tokio::fs::metadata(&data_dir).await.is_ok(),
        "decommission must retain the final guardian data directory"
    );

    fleet.shutdown().await;
}

#[tokio::test]
async fn formed_watchdog_tracks_health_without_refetching_the_durable_invite() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 127).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));
    let data_dir = seat_data_dir(&config.process, seat.facts().seat_no);
    let invite_gate = Arc::new(Notify::new());
    let fake = fleet
        .form_fake_child(
            &seat_id,
            FakeApiState {
                invite_code: Some(invite.0.clone()),
                invite_gate: Some(invite_gate),
                ..Default::default()
            },
        )
        .await;

    seat.watchdog_tick_for_test().await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), seat.report())
            .await
            .expect("formed status does not call the blocked invite endpoint")
            .unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running {
                invite_code: invite
            },
            health: SeatHealth::Healthy,
        }
    );

    tokio::fs::remove_dir_all(&data_dir).await.unwrap();
    seat.watchdog_tick_for_test().await;
    tokio::fs::create_dir_all(&data_dir).await.unwrap();
    assert!(matches!(
        seat.report().await.unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running { .. },
            health: SeatHealth::Unavailable,
        }
    ));
    seat.watchdog_tick_for_test().await;

    fake.set_consensus_running(false);
    seat.watchdog_tick_for_test().await;
    assert!(matches!(
        seat.report().await.unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running { .. },
            health: SeatHealth::Unavailable,
        }
    ));

    fake.set_consensus_running(true);
    seat.watchdog_tick_for_test().await;
    assert!(matches!(
        seat.report().await.unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running { .. },
            health: SeatHealth::Healthy,
        }
    ));
    fleet.shutdown().await;
}

#[tokio::test]
async fn status_is_prompt_while_the_seat_loop_is_waiting_on_health() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 128).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));

    let probe_entered = Arc::new(Notify::new());
    let probe_gate = Arc::new(Notify::new());
    let fake = fleet
        .form_fake_child(
            &seat_id,
            FakeApiState {
                invite_code: Some(invite.0.clone()),
                ..Default::default()
            },
        )
        .await;
    fake.set_consensus_running(false);
    seat.watchdog_tick_for_test().await;
    fake.modify_state(|state| {
        state.consensus_running = true;
        state.probe_entered = Some(probe_entered.clone());
        state.probe_gate = Some(probe_gate.clone());
    });

    let watchdog = {
        let seat = seat.clone();
        tokio::spawn(async move { seat.watchdog_tick_for_test().await })
    };
    probe_entered.notified().await;
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(500), seat.report())
            .await
            .expect("status does not wait for the occupied seat loop")
            .unwrap(),
        SeatReport::Active {
            phase: SeatPhase::Running {
                invite_code: invite,
            },
            health: SeatHealth::Unavailable,
        }
    );
    probe_gate.notify_one();
    watchdog.await.unwrap();
    fleet.shutdown().await;
}

#[tokio::test]
async fn watchdog_restarts_a_child_unresponsive_for_the_whole_limit() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    // Longer than the API client's reconnect after a restart, which the
    // replacement's first probe can wait out (see below).
    config.respawn.unresponsive_restart_after = Duration::from_secs(2);
    let invite = fixture_invite_code(&fixture_client_config(), 0);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![],
        vec![FakeDkgStep::Message(ChildMessage::Hello {
            proto: PROTOCOL_VERSION,
            code_version: "fake-fedimintd".to_owned(),
            state: ChildState::AlreadyConfigured {
                invite_code: invite,
            },
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 132).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let spawns = spawner.spawn_count();

    // An answer in between restarts the limit.
    fake.set_consensus_running(false);
    seat.watchdog_tick_for_test().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    fake.set_consensus_running(true);
    seat.watchdog_tick_for_test().await;
    fake.set_consensus_running(false);
    seat.watchdog_tick_for_test().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    seat.watchdog_tick_for_test().await;
    // Longer than the respawn backoff, so a wrongful restart would show.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(spawner.spawn_count(), spawns, "no restart before the limit");

    tokio::time::sleep(Duration::from_millis(900)).await;
    seat.watchdog_tick_for_test().await;
    tokio::time::timeout(Duration::from_secs(4), async {
        while spawner.spawn_count() == spawns {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the unresponsive child is replaced");

    // The replacement gets its own full limit. After a restart the seat's
    // API client reconnects, and Fedimint's connection pool first waits
    // 500ms plus up to as much jitter. The first probe can therefore reach
    // its 1s timeout before it reaches the replacement. A timed-out probe
    // also counts as unanswered, so a second tick within the limit must not
    // restart the replacement either.
    let replacement = fleet
        .configure_fake_child(&seat_id, FakeApiState::default())
        .await;
    for _ in 0..2 {
        seat.watchdog_tick_for_test().await;
        if replacement.state().probe_calls > 0 {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(replacement.state().probe_calls, 1);
    assert_eq!(spawner.spawn_count(), spawns + 1);
    fleet.shutdown().await;
}

#[tokio::test]
async fn watchdog_never_probes_unformed_data_loss_or_decommissioned_seats() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 3, reserved_port_base(3)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();

    let (_, unformed_id) = create_free_seat(&fleet, 129).await;
    let unformed = fleet.seat_by_id(&unformed_id).unwrap();
    let unformed_fake = fleet
        .configure_fake_child(
            &unformed_id,
            FakeApiState {
                consensus_running: true,
                ..Default::default()
            },
        )
        .await;
    unformed.watchdog_tick_for_test().await;
    assert_eq!(unformed_fake.state().probe_calls, 0);

    let (_, data_loss_id) = create_free_seat(&fleet, 130).await;
    let data_loss = fleet.seat_by_id(&data_loss_id).unwrap();
    let data_loss_fake = fleet
        .form_fake_child(&data_loss_id, running_federation(0, None))
        .await;
    let data_loss_probe_calls = data_loss_fake.state().probe_calls;
    tokio::fs::remove_dir_all(seat_data_dir(
        &fleet.config.process,
        data_loss.facts().seat_no,
    ))
    .await
    .unwrap();
    data_loss.watchdog_tick_for_test().await;
    assert_eq!(data_loss_fake.state().probe_calls, data_loss_probe_calls);

    let (decommissioned_fa, decommissioned_id) = create_free_seat(&fleet, 131).await;
    let decommissioned = fleet.seat_by_id(&decommissioned_id).unwrap();
    let decommissioned_codes =
        scripted_dkg_codes(&fleet, &decommissioned_fa, &decommissioned_id).await;
    let decommissioned_fake = fleet
        .configure_fake_child(
            &decommissioned_id,
            FakeApiState {
                consensus_running: true,
                ..Default::default()
            },
        )
        .await;
    assert!(decommissioned.decommission().await.unwrap());
    assert!(matches!(
        decommissioned.restart_dkg(&decommissioned_codes).await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::Decommissioned
        })
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(decommissioned_fake.state().probe_calls, 0);
    fleet.shutdown().await;
}

#[tokio::test]
async fn restart_losing_the_completion_race_reports_formed_without_starting_again() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let invite = InviteCode(fixture_invite_code(&fixture_client_config(), 0));
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![
            FakeDkgStep::Message(ChildMessage::DkgStarted {}),
            FakeDkgStep::InstallFinalOnStop,
        ],
        vec![FakeDkgStep::Message(ChildMessage::Hello {
            proto: PROTOCOL_VERSION,
            code_version: "fake-fedimintd".to_owned(),
            state: ChildState::AlreadyConfigured {
                invite_code: invite.0.clone(),
            },
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 126).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    assert_eq!(
        restart_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap(),
        ServiceStatus::Running
    );
    assert_eq!(
        fleet.db.formed_federation_invite(&seat_id).await.unwrap(),
        Some(invite)
    );
    assert_eq!(
        spawner.spawn_count(),
        2,
        "the unknown-formed race replaces the child"
    );
    assert_eq!(
        spawner.request_count(),
        1,
        "completed config must not replay inputs"
    );
    assert!(fleet.db.dkg_inputs(&seat_id).await.unwrap().is_none());
    assert!(matches!(
        fleet
            .seat_by_id(&seat_id)
            .unwrap()
            .restart_dkg(&codes)
            .await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::Running
        })
    ));
    assert_eq!(
        spawner.spawn_count(),
        2,
        "a known-formed restart is refused without touching the guardian"
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn restart_from_uninitialized_replaces_the_child_and_starts_dkg() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 136).await;
    let old_child = fleet
        .configure_fake_child(&seat_id, FakeApiState::default())
        .await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;

    assert_eq!(
        restart_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap(),
        ServiceStatus::DkgInProcess
    );
    assert_eq!(
        fleet.seat_by_id(&seat_id).unwrap().cached_report_for_test(),
        SeatReport::Active {
            phase: SeatPhase::DkgInProgress,
            health: SeatHealth::Healthy,
        }
    );
    let replacement = fleet
        .configure_fake_child(
            &seat_id,
            FakeApiState {
                consensus_running: true,
                ..Default::default()
            },
        )
        .await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let api = FedimintApi::new(
        fleet.fedimint_connectors.clone(),
        seat.ports().api(),
        &fleet.identity().derive_seat_keys(&seat_id).api_auth,
    );
    api.probe().await.unwrap();
    old_child.set_consensus_running(false);
    assert!(replacement.state().consensus_running);
    assert_eq!(spawner.spawn_count(), 2);
    assert_eq!(spawner.request_count(), 1);
    fleet.shutdown().await;
}

#[tokio::test]
async fn restart_replaces_an_acknowledged_ceremony_while_start_refuses_it() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 137).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();

    assert!(matches!(
        start_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::DkgInProcess
        })
    ));
    assert_eq!(
        restart_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap(),
        ServiceStatus::DkgInProcess
    );
    assert_eq!(spawner.spawn_count(), 2);
    assert_eq!(spawner.request_count(), 2);
    fleet.shutdown().await;
}

#[tokio::test]
async fn start_dkg_rejects_invalid_bare_codes_before_any_side_effect() {
    use fedimint_core::base32::{self, FEDIMINT_PREFIX};
    use fedimint_core::setup_code::PeerSetupCode;

    let temp = TempDir::new().unwrap();
    let fleet = open_fleet(
        config(&temp, 1, reserved_port_base(1)).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 53).await;
    let _seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .configure_fake_child(&seat_id, FakeApiState::default())
        .await;

    let own_code = dkg_code(&fleet, &fa_id, &seat_id, None).await.unwrap();
    let peers = fixture_dkg_codes(6);
    let mut valid = vec![own_code.clone()];
    valid.extend(peers.iter().cloned());

    let replace_peer = |replacement: GuardianCode| {
        let mut codes = valid.clone();
        codes[1] = replacement;
        codes
    };
    let replace_own = |replacement: GuardianCode| {
        let mut codes = valid.clone();
        codes[0] = replacement;
        codes
    };
    let mut invalid = Vec::<(&str, Vec<GuardianCode>, &str)>::new();
    invalid.push((
        "invalid upstream setup",
        replace_peer(GuardianCode("not-a-fedimint-setup-code".to_owned())),
        "Invalid prefix",
    ));
    let mut duplicate_setup = valid.clone();
    duplicate_setup[2] = duplicate_setup[1].clone();
    invalid.push((
        "duplicate setup code",
        duplicate_setup,
        "duplicate guardian code",
    ));

    let mut altered_own: PeerSetupCode =
        base32::decode_prefixed(FEDIMINT_PREFIX, &own_code.0).unwrap();
    altered_own.name.push_str("-substituted");
    invalid.push((
        "own setup changed",
        replace_own(bare_dkg_code(altered_own)),
        "own guardian code failed deterministic recomputation",
    ));

    let without_own = fixture_dkg_codes(7);
    invalid.push((
        "own setup missing",
        without_own.iter().cloned().collect(),
        "own guardian code missing",
    ));

    let probe_calls_before = fake.state().probe_calls;
    for (case, codes, expected_error) in invalid {
        let error = start_dkg(&fleet, &fa_id, &seat_id, &codes)
            .await
            .expect_err(case);
        assert!(
            fleet.db.dkg_inputs(&seat_id).await.unwrap().is_none(),
            "{case}: invalid input was retained"
        );
        assert!(
            matches!(&error, SeatVerbError::InvalidDkgInput(message) if message.contains(expected_error)),
            "{case}: {error:?}"
        );
        let child = fake.state();
        assert_eq!(
            child.probe_calls, probe_calls_before,
            "{case}: child probed"
        );
        assert!(!child.consensus_running, "{case}: DKG started");
        assert!(
            fleet
                .db
                .formed_federation_invite(&seat_id)
                .await
                .unwrap()
                .is_none(),
            "{case}: formed record written"
        );
    }
    fleet.shutdown().await;
}

/// A canonical directory whose entry for `own_peer` is signed by `own_keys`
/// — the shape an honest FA assembles for the guardian holding those keys.
fn fixture_directory_bound_to(
    config: &fedimint_core::config::ClientConfig,
    own_peer: usize,
    own_keys: &nostr_sdk::Keys,
) -> String {
    fedi_decentralized_domain::MgSeatBindings::new((0..4).map(|peer| {
        if peer == own_peer {
            peer_binding_signed_by(config, peer, own_keys, fee_account(0x20 + peer as u8))
        } else {
            peer_binding(config, peer, fee_account(0x20 + peer as u8))
        }
    }))
    .unwrap()
    .canonical_string()
    .unwrap()
}

#[tokio::test]
async fn peer_attestation_binds_this_seats_own_config_hash_and_peer() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 61).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    // This guardian is peer 2, so an implementation that assumed the first
    // peer, or read the peer from anywhere but the invite code, gets it wrong.
    let _fake = fleet
        .form_fake_child(&seat_id, running_federation(2, None))
        .await;

    let binding = seat.federation_binding().await.unwrap();
    let expected = fedi_decentralized_domain::federation_seats(&fixture_client_config()).unwrap();

    // The config hash is the value a verifier independently re-derives from
    // the invite-code download; a one-byte disagreement silently fails every
    // liquidity request, so it is the assertion that matters most here.
    assert_eq!(
        binding.federation.federation_config_hash(),
        expected.federation_config_hash()
    );
    assert_eq!(binding.federation.federation_id(), expected.federation_id());
    assert_eq!(binding.seat.peer_id.0, "2");
    assert_eq!(binding.seat.guardian_identity.0, FIXTURE_GUARDIAN_KEYS[2]);
    fleet.shutdown().await;
}

/// The fixture federation formed with Fedi's social-recovery module.
fn fixture_client_config_with_fedi_social() -> fedimint_core::config::ClientConfig {
    use fedimint_core::config::ClientModuleConfig;
    use fedimint_core::encoding::DynRawFallback;
    use fedimint_core::module::ModuleConsensusVersion;

    let mut config = fixture_client_config();
    config.modules.insert(
        FAKE_FEDI_SOCIAL_INSTANCE_ID,
        ClientModuleConfig {
            kind: fedi_social_server::common::KIND,
            version: ModuleConsensusVersion::new(0, 0),
            config: DynRawFallback::Raw {
                module_instance_id: FAKE_FEDI_SOCIAL_INSTANCE_ID,
                raw: vec![0x03],
            },
        },
    );
    config
}

/// The linked device's social-recovery verbs ask each running seat's own
/// fedimintd, with that seat's API password, and act only on the seat whose
/// federation holds the recovery.
#[tokio::test]
async fn social_recovery_is_found_and_approved_only_on_the_seat_holding_it() {
    use fedi_decentralized_service_manifold_guardian::GuardianLinkError;
    use fedi_social_server::common::common::{RecoveryId, VerificationDocument};

    let temp = TempDir::new().unwrap();
    let fleet = open_fleet(
        config(&temp, 2, reserved_port_base(2)).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    let recovery = |byte: u8| {
        RecoveryId(
            fedimint_core::secp256k1::SecretKey::from_slice(&[byte; 32])
                .unwrap()
                .public_key(fedimint_core::secp256k1::SECP256K1),
        )
    };
    let id = recovery(7);
    let id_json = serde_json::to_value(id).unwrap();
    let video = b"a member reads the sentence".to_vec();
    let held = std::collections::BTreeMap::from([(
        id_json.as_str().unwrap().to_owned(),
        serde_json::to_value(VerificationDocument::from_raw(&video)).unwrap(),
    )]);
    // A federation without the module is never asked, even if its child
    // would answer: the module is what holds recoveries.
    let (_, plain_seat) = create_free_seat(&fleet, 150).await;
    let plain = fleet
        .form_fake_child(
            &plain_seat,
            FakeApiState {
                social_recoveries: held.clone(),
                ..running_federation(0, None)
            },
        )
        .await;
    let (_, holder_seat) = create_free_seat(&fleet, 151).await;
    let holder_config = fixture_client_config_with_fedi_social();
    let holder = fleet
        .form_fake_child(
            &holder_seat,
            FakeApiState {
                client_config: Some(serde_json::to_value(&holder_config).unwrap()),
                social_recoveries: held,
                ..running_federation(1, None)
            },
        )
        .await;
    let holder_auth = Some(fleet.identity().derive_seat_keys(&holder_seat).api_auth);

    assert_eq!(fleet.social_recovery_video(id).await.unwrap(), video);
    assert_eq!(
        fleet.social_recovery_video(recovery(8)).await.unwrap_err(),
        GuardianLinkError::RecoveryNotFound
    );
    fleet.approve_social_recovery(id).await.unwrap();
    assert_eq!(
        fleet
            .approve_social_recovery(recovery(8))
            .await
            .unwrap_err(),
        GuardianLinkError::RecoveryNotFound
    );

    let plain_state = plain.state();
    assert!(plain_state.social_verification_requests.is_empty());
    assert!(plain_state.social_approvals.is_empty());
    let holder_state = holder.state();
    assert!(
        holder_state
            .social_verification_requests
            .iter()
            .all(|(_, auth)| *auth == holder_auth)
    );
    assert_eq!(holder_state.social_approvals, vec![(id_json, holder_auth)]);

    // A seat that could hold it but does not answer makes not-found unknown.
    holder.modify_state(|state| state.api_cut = true);
    assert_eq!(
        fleet.social_recovery_video(recovery(8)).await.unwrap_err(),
        GuardianLinkError::RecoveryUnavailable
    );
    assert_eq!(
        fleet.approve_social_recovery(id).await.unwrap_err(),
        GuardianLinkError::RecoveryUnavailable
    );
    assert_eq!(holder.state().social_approvals.len(), 1);
    fleet.shutdown().await;
}

#[tokio::test]
async fn register_gateway_uses_the_discovered_lnv2_module_and_admin_auth() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 66).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let _baseline = fake.state();
    let gateway = fedimint_core::util::SafeUrl::parse("https://gateway.example/api").unwrap();

    assert!(seat.register_gateway(gateway.clone()).await.unwrap());
    assert!(!seat.register_gateway(gateway).await.unwrap());
    let state = fake.state();
    assert_eq!(
        state.lnv2_gateways.into_iter().collect::<Vec<_>>(),
        vec!["https://gateway.example/api"]
    );
    assert_eq!(
        state.lnv2_gateway_auth,
        vec![
            Some(
                fleet
                    .identity()
                    .derive_seat_keys(&seat_id)
                    .api_auth
                    .as_str()
                    .to_owned()
            );
            2
        ]
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn federation_binding_is_refused_before_consensus() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 62).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let _fake = fleet
        .configure_fake_child(&seat_id, FakeApiState::default())
        .await;

    // Nothing to attest to before DKG: there is no final config yet.
    assert!(matches!(
        seat.federation_binding().await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::New
        })
    ));
    fleet.shutdown().await;
}

#[tokio::test]
async fn one_mg_capability_authorizes_nonblocking_discovery_metrics_and_journals() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 2, reserved_port_base(2)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, first) = create_free_seat(&fleet, 69).await;
    let (_, second) = create_free_seat(&fleet, 70).await;

    let (generation, capability) = fleet.telemetry_registration_capability();
    assert_eq!(generation, 0);
    assert_eq!(
        fleet.telemetry_registration_capability(),
        (generation, capability.clone()),
        "an idempotent resend must reuse one generation/capability pair"
    );
    fleet.authorize_telemetry(&capability).unwrap();
    assert!(matches!(
        fleet.authorize_telemetry(
            &fedi_decentralized_service_manifold_guardian::TelemetryCapability::from_bytes(
                [0xff; 32]
            )
        ),
        Err(TelemetryAccessError::Unauthorized)
    ));

    fleet.reenroll_telemetry().await.unwrap();
    tokio::time::timeout(EVENTUALLY, fleet.telemetry_registration_changed())
        .await
        .expect("rotation leaves a registration wake permit");
    let (rotated_generation, rotated) = fleet.telemetry_registration_capability();
    assert_eq!(rotated_generation, generation + 1);
    assert_ne!(rotated, capability);
    assert!(matches!(
        fleet.authorize_telemetry(&capability),
        Err(TelemetryAccessError::Unauthorized)
    ));
    fleet.authorize_telemetry(&rotated).unwrap();

    // Created seats have unavailable children. Discovery reads only the
    // shared cache, so it still lists both immediately as forming.
    let seats = fleet.telemetry_seats().unwrap();
    assert_eq!(seats.len(), 2);
    assert!(
        seats
            .iter()
            .all(|seat| seat.state == GuardianTelemetrySeatState::Forming)
    );
    assert_eq!(
        seats
            .iter()
            .map(|seat| seat.seat_id.clone())
            .collect::<Vec<_>>(),
        {
            let mut ids = vec![first.clone(), second.clone()];
            ids.sort();
            ids
        }
    );

    let first_listed = first.clone();
    let mut expected = vec![
        SafeEventJournal::Mg,
        SafeEventJournal::Seat { seat_id: first },
        SafeEventJournal::Seat { seat_id: second },
    ];
    expected[1..].sort();
    assert_eq!(fleet.safe_event_journals(), expected);
    assert_eq!(
        fleet.safe_event_journal_dir(&SafeEventJournal::Mg),
        Some(config.process.data_root.join("safe-events/fman"))
    );

    // The seats host's journal is listed, last, once a seats host wrote it.
    assert_eq!(
        fleet.safe_event_journal_dir(&SafeEventJournal::SeatsHost),
        None
    );
    let seats_host_journal = config.process.data_root.join("safe-events/seats-host");
    std::fs::create_dir_all(&seats_host_journal).unwrap();
    expected.push(SafeEventJournal::SeatsHost);
    assert_eq!(fleet.safe_event_journals(), expected);
    assert_eq!(
        fleet.safe_event_journal_dir(&SafeEventJournal::SeatsHost),
        Some(seats_host_journal)
    );

    // A decommissioned seat stays listed, stating that it ended.
    assert!(fleet.decommission_seat(&first_listed).await.unwrap());
    assert_eq!(
        telemetry_state(&fleet, &first_listed),
        GuardianTelemetrySeatState::Decommissioned
    );
    assert_eq!(fleet.telemetry_seats().unwrap().len(), 2);

    fleet.shutdown().await;
}

#[tokio::test]
async fn global_telemetry_rotation_survives_restart() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (original_generation, original) = fleet.telemetry_registration_capability();
    fleet.reenroll_telemetry().await.unwrap();
    let (rotated_generation, rotated) = fleet.telemetry_registration_capability();
    assert_eq!(rotated_generation, original_generation + 1);
    assert_ne!(rotated, original);
    fleet.shutdown().await;
    drop(fleet);

    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    assert_eq!(
        reopened.telemetry_registration_capability(),
        (rotated_generation, rotated.clone())
    );
    assert!(matches!(
        reopened.authorize_telemetry(&original),
        Err(TelemetryAccessError::Unauthorized)
    ));
    reopened.authorize_telemetry(&rotated).unwrap();
    reopened.shutdown().await;
}

#[tokio::test]
async fn meta_write_refuses_unknown_keys_and_bad_values_without_submitting() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 63).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let baseline = fake.state();

    // A key with no compiled validator is refused rather than relayed.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey("fedi:something_else".to_owned()),
            MetaFieldValue("anything".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaKeyRefused)
    ));
    let child_calls = fake.state();
    assert_eq!(child_calls.probe_calls, baseline.probe_calls);
    assert_eq!(
        child_calls.client_config_calls,
        baseline.client_config_calls
    );
    assert_eq!(
        child_calls.meta_consensus_calls,
        baseline.meta_consensus_calls
    );

    // An absolute resource cap still runs before any child call.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey(
                fedi_decentralized_service_manifold_guardian::FEDERATION_NAME_META_FIELD_KEY
                    .to_owned(),
            ),
            MetaFieldValue(" ".repeat(65_537)),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));
    let child_calls = fake.state();
    assert_eq!(child_calls.probe_calls, baseline.probe_calls);
    assert_eq!(
        child_calls.client_config_calls,
        baseline.client_config_calls
    );
    assert_eq!(
        child_calls.meta_consensus_calls,
        baseline.meta_consensus_calls
    );
    assert!(child_calls.meta_submissions.is_empty());

    // Even an unknown key at the transport scale is classified without
    // touching the child or logging the attacker-controlled bytes.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey("x".repeat(65_537)),
            MetaFieldValue("anything".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaKeyRefused)
    ));
    let child_calls = fake.state();
    assert_eq!(child_calls.probe_calls, baseline.probe_calls);
    assert_eq!(
        child_calls.client_config_calls,
        baseline.client_config_calls
    );
    assert_eq!(
        child_calls.meta_consensus_calls,
        baseline.meta_consensus_calls
    );

    // A directory that is not canonical JSON.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey(fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned()),
            MetaFieldValue("{\"version\":1}".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaKeyRefused)
    ));

    // A well-formed directory for a *different* federation: the MG checks
    // the value against its own live config, not merely its shape.
    let mut other = fixture_client_config();
    other.global.consensus_version = fedimint_core::module::CoreConsensusVersion::new(2, 0);
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey(fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned()),
            MetaFieldValue(fixture_directory(&other)),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaKeyRefused)
    ));

    assert!(
        fake.state().meta_submissions.is_empty(),
        "a refused proposal must never reach fedimintd"
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn set_meta_refuses_formation_owned_directory_and_recipient_keys() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 68).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let baseline = fake.state();

    for key in [
        fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY,
        crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY,
    ] {
        assert!(matches!(
            seat.submit_meta_field(
                MetaConsensusBase::Absent,
                MetaFieldKey(key.to_owned()),
                MetaFieldValue("not inspected".to_owned()),
                Some(100),
                NO_FEE_FLOOR,
            )
            .await,
            Err(SeatVerbError::MetaKeyRefused)
        ));
    }
    let state = fake.state();
    assert_eq!(state.client_config_calls, baseline.client_config_calls);
    assert_eq!(state.meta_consensus_calls, baseline.meta_consensus_calls);
    assert!(state.meta_submissions.is_empty());
    fleet.shutdown().await;
}

#[tokio::test]
async fn meta_write_submits_the_directory_and_keeps_the_other_fields() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 64).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    // The federation already publishes an unrelated meta field; the write is a
    // read-modify-write over the whole object, so losing it would be silent.
    let existing = serde_json::to_vec(&serde_json::json!({ "fedi:welcome": "hello" })).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;

    // This guardian is peer 0, so the honest directory binds that seat to
    // this install's own attestation key.
    let directory = fixture_directory_bound_to(
        &fixture_client_config(),
        0,
        &fleet.identity().derive_service_nostr_keys(),
    );
    seat.propose_formation_meta(
        MetaConsensusBase::from_consensus(Some((0, &existing))),
        formation_seat_bindings(&directory),
        fee_account(0x30),
        5_000,
        NO_FEE_FLOOR,
        guardian_verification_fee_account(),
    )
    .await
    .unwrap();

    // A different field is a distinct whole-object target and is valid only
    // after the first target has become the fresh consensus base.
    let adopted_directory = fake.state().meta_submissions[0].clone();
    let adopted_revision = fake.set_meta_consensus(Some(adopted_directory.clone()));

    // Validation checks the trimmed value but submits the exact
    // original string. Preserve that behavior at the semantic maximum.
    let padded_name = format!(" {} ", "n".repeat(30));
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((adopted_revision, &adopted_directory))),
        MetaFieldKey(
            fedi_decentralized_service_manifold_guardian::FEDERATION_NAME_META_FIELD_KEY.to_owned(),
        ),
        MetaFieldValue(padded_name.clone()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .unwrap();

    let submissions = fake.state().meta_submissions;
    assert_eq!(submissions.len(), 2);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&submissions[0]).unwrap();
    assert_eq!(
        submitted["fedi:welcome"],
        serde_json::Value::String("hello".to_owned()),
    );
    // A JSON *string* field, which is how FLIP's preview reads it back.
    assert_eq!(
        submitted[fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY],
        serde_json::Value::String(directory.clone()),
    );
    let padded_submission: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&submissions[1]).unwrap();
    assert_eq!(
        padded_submission
            [fedi_decentralized_service_manifold_guardian::FEDERATION_NAME_META_FIELD_KEY],
        serde_json::Value::String(padded_name),
    );
    assert_eq!(
        padded_submission[fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY],
        serde_json::Value::String(directory),
    );
    // The vote is admin-authed; an unauthenticated submit is not a vote.
    assert_eq!(
        fake.state().meta_submission_auth[0].as_deref(),
        Some(
            fleet
                .identity()
                .derive_seat_keys(&seat_id)
                .api_auth
                .as_str()
        ),
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn app_setting_write_submits_the_exact_string_and_refuses_fedi_operated_keys() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 74).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let existing = serde_json::to_vec(&serde_json::json!({ "federation_name": "Keep" })).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;

    // Fedi-operated keys stay refused before child access.
    for key in [
        "vetted_gateways",
        "recurringd_api",
        "fedi:popup_end_timestamp",
    ] {
        assert!(matches!(
            seat.submit_meta_field(
                MetaConsensusBase::from_consensus(Some((0, &existing))),
                MetaFieldKey(key.to_owned()),
                MetaFieldValue("[]".to_owned()),
                Some(100),
                NO_FEE_FLOOR,
            )
            .await,
            Err(SeatVerbError::MetaKeyRefused)
        ));
    }
    assert!(fake.state().meta_submissions.is_empty());

    // The app parses list settings from a JSON string, so the MG must submit
    // the list as that string rather than as a nested JSON array.
    let rooms = r#"["!lobby:matrix.example.com"]"#;
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &existing))),
        MetaFieldKey("fedi:default_group_chats".to_owned()),
        MetaFieldValue(rooms.to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .unwrap();
    let submissions = fake.state().meta_submissions;
    assert_eq!(submissions.len(), 1);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&submissions[0]).unwrap();
    assert_eq!(
        submitted["fedi:default_group_chats"],
        serde_json::Value::String(rooms.to_owned()),
    );
    assert_eq!(
        submitted["federation_name"],
        serde_json::Value::String("Keep".to_owned()),
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn generic_meta_write_preserves_formation_owned_fields_without_revalidating_them() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 70).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();

    // A threshold-replaced recipient value is a seat-integrity/lifecycle
    // concern, not authority for SetMetaField to rewrite or reinterpret it.
    // Maintenance changes only the requested field and carries every other
    // consensus byte through unchanged.
    let replaced_recipients = "threshold-controlled value";
    let current = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY,
            serde_json::Value::String("threshold-controlled directory".to_owned()),
        ),
        (
            crate::guardian_fee::SEND_PPM_META_KEY,
            // Deliberately below any published floor: carry-forward is not a
            // new rate proposal.
            serde_json::Value::String("5".to_owned()),
        ),
        (
            crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY,
            serde_json::Value::String(replaced_recipients.to_owned()),
        ),
    ]))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(current.clone())))
        .await;

    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &current))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Renamed".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("an unrelated write does not adjudicate threshold-controlled recipients");

    let state = fake.state();
    assert_eq!(state.meta_submissions.len(), 1);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&state.meta_submissions[0]).unwrap();
    assert_eq!(
        submitted[crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY],
        serde_json::Value::String(replaced_recipients.to_owned()),
    );
    assert_eq!(
        submitted[crate::guardian_fee::SEND_PPM_META_KEY],
        serde_json::Value::String("5".to_owned()),
    );
    assert_eq!(
        submitted[FEDERATION_NAME_META_FIELD_KEY],
        serde_json::Value::String("Renamed".to_owned()),
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn live_structural_policy_excluding_our_account_reports_no_matching_share() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 70).await;
    let verification = guardian_verification_fee_account();
    let directory = fixture_directory(&fixture_client_config());
    let guardians = (0..4)
        .map(|peer| fee_account(0x20 + peer))
        .collect::<Vec<_>>();
    let mut recipients = guardians
        .iter()
        .cloned()
        .map(|account| fee_recipient(account, crate::guardian_fee::GUARDIAN_RECIPIENT_WEIGHT))
        .collect::<Vec<_>>();
    recipients.push(fee_recipient(
        fee_account(0x30),
        crate::guardian_fee::FA_RECIPIENT_WEIGHT,
    ));
    recipients.push(fee_recipient(
        verification.clone(),
        crate::guardian_fee::GUARDIAN_VERIFICATION_FEE_WEIGHT,
    ));
    recipients.sort_by_key(|recipient| recipient.account.as_account().id());
    let recipients =
        crate::guardian_fee::canonical_proposal(5_000, &recipients, &guardians, &verification)
            .unwrap();
    let meta = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY,
            serde_json::Value::String(directory),
        ),
        (
            crate::guardian_fee::SEND_PPM_META_KEY,
            serde_json::Value::String("5000".to_owned()),
        ),
        (
            crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY,
            serde_json::Value::String(recipients),
        ),
    ]))
    .unwrap();
    let _fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(meta)))
        .await;

    let guardian_fee = crate::admin::read_seat_guardian_fee(&fleet, &seat_id).await;
    assert!(guardian_fee["our_weight"].is_null());
    assert_eq!(guardian_fee["share_matches_policy"], false);
    fleet.shutdown().await;
}

#[tokio::test]
async fn malformed_live_fee_metadata_reports_a_policy_error() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 70).await;
    let malformed = serde_json::to_vec(&std::collections::BTreeMap::from([(
        crate::guardian_fee::SEND_PPM_META_KEY,
        serde_json::json!(5_000),
    )]))
    .unwrap();
    let _fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(malformed)))
        .await;

    let guardian_fee = crate::admin::read_seat_guardian_fee(&fleet, &seat_id).await;
    assert!(
        guardian_fee["policy_error"]
            .as_str()
            .is_some_and(|error| error.contains("metadata values must be strings"))
    );
    assert!(guardian_fee.get("share_matches_policy").is_none());
    fleet.shutdown().await;
}

#[tokio::test]
async fn meta_write_refuses_a_stale_base_without_submitting() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 65).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let existing = serde_json::to_vec(&serde_json::json!({ "existing": "preserve me" })).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;

    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::Absent,
            MetaFieldKey(
                fedi_decentralized_service_manifold_guardian::FEDERATION_NAME_META_FIELD_KEY
                    .to_owned(),
            ),
            MetaFieldValue("New Federation".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaConsensusChanged)
    ));
    assert!(
        fake.state().meta_submissions.is_empty(),
        "a stale mutation must never cast a guardian vote"
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn meta_write_enforces_the_complete_object_cap_before_parse_and_submit() {
    fn padding_object(total_bytes: usize) -> Vec<u8> {
        let empty = serde_json_canonicalizer::to_vec(&serde_json::json!({ "padding": "" }))
            .expect("fixture canonicalizes");
        assert!(total_bytes >= empty.len());
        serde_json_canonicalizer::to_vec(&serde_json::json!({
            "padding": "a".repeat(total_bytes - empty.len())
        }))
        .expect("fixture canonicalizes")
    }

    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 66).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();

    let target_without_padding =
        serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
            (
                FEDERATION_NAME_META_FIELD_KEY,
                serde_json::Value::String("Bounded Federation".to_owned()),
            ),
            ("padding", serde_json::Value::String(String::new())),
        ]))
        .unwrap();
    let padding = "a".repeat(FEDERATION_METADATA_OBJECT_MAX_BYTES - target_without_padding.len());
    let existing = serde_json_canonicalizer::to_vec(&serde_json::json!({
        "padding": padding,
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &existing))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Bounded Federation".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("the inclusive complete-object cap is accepted");
    assert_eq!(
        fake.state().meta_submissions[0].len(),
        FEDERATION_METADATA_OBJECT_MAX_BYTES
    );

    let target_oversized_padding =
        "a".repeat(FEDERATION_METADATA_OBJECT_MAX_BYTES - target_without_padding.len() + 1);
    let under_cap_source = serde_json_canonicalizer::to_vec(&serde_json::json!({
        "padding": target_oversized_padding,
    }))
    .unwrap();
    assert!(under_cap_source.len() < FEDERATION_METADATA_OBJECT_MAX_BYTES);
    let fake = fleet
        .form_fake_child(
            &seat_id,
            running_federation(0, Some(under_cap_source.clone())),
        )
        .await;
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::from_consensus(Some((0, &under_cap_source))),
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Bounded Federation".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));
    assert!(
        fake.state().meta_submissions.is_empty(),
        "an under-cap source whose merged target exceeds the cap is never submitted"
    );

    let oversized = padding_object(FEDERATION_METADATA_OBJECT_MAX_BYTES + 1);
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(oversized.clone())))
        .await;
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::from_consensus(Some((0, &oversized))),
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Never Parsed".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));
    let calls = fake.state();
    assert_eq!(calls.meta_consensus_calls, 1);
    assert!(calls.meta_submissions.is_empty());
    fleet.shutdown().await;
}

#[tokio::test]
async fn same_base_admission_fences_a_handler_delayed_before_the_seat_queue() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 67).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let original = serde_json_canonicalizer::to_vec(&serde_json::json!({
        "unrelated": "preserved",
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(original.clone())))
        .await;
    let base = MetaConsensusBase::from_consensus(Some((0, &original)));

    // Logical request A exists first but is held before `commands.send`, as an
    // independently scheduled Iroh handler can be. Request B reaches the
    // single-owner seat loop first and submits a different target for O.
    let release_a = Arc::new(tokio::sync::Notify::new());
    let mut delayed_a = tokio::spawn({
        let seat = seat.clone();
        let release_a = release_a.clone();
        async move {
            release_a.notified().await;
            seat.submit_meta_field(
                base,
                MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
                MetaFieldValue("Older A".to_owned()),
                None,
                NO_FEE_FLOOR,
            )
            .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut delayed_a)
            .await
            .is_err(),
        "logical request A is held before entering the seat queue"
    );

    seat.submit_meta_field(
        base,
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Newer B".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("request B submits first");
    assert_eq!(fake.state().meta_submissions.len(), 1);

    // Consensus is deliberately still O. Without the per-base admission
    // fence, delayed A would pass the ordinary base check here and cast a
    // conflicting late whole-object vote. The refusal is the distinct
    // pinned-target error, not the retryable stale-base answer: rereading
    // cannot clear it while consensus stays at O.
    release_a.notify_one();
    assert!(matches!(
        delayed_a.await.unwrap(),
        Err(SeatVerbError::MetaTargetConflict)
    ));
    let state = fake.state();
    assert_eq!(state.meta_consensus.as_deref(), Some(original.as_slice()));
    assert_eq!(state.meta_submissions.len(), 1);
    let accepted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&state.meta_submissions[0]).unwrap();
    assert_eq!(
        accepted.get(FEDERATION_NAME_META_FIELD_KEY),
        Some(&serde_json::Value::String("Newer B".to_owned()))
    );
    assert_eq!(
        accepted.get("unrelated"),
        Some(&serde_json::Value::String("preserved".to_owned()))
    );

    // Once peers adopt B, the old request is a plain stale base — the
    // ordinary retryable `MetaConsensusChanged`, byte-identical to before the
    // pinned-target distinction — and no A proposal can restore the original
    // whole object.
    fake.set_meta_consensus(Some(state.meta_submissions[0].clone()));
    assert!(matches!(
        seat.submit_meta_field(
            base,
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Older A".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaConsensusChanged)
    ));
    assert_eq!(fake.state().meta_submissions.len(), 1);
    fleet.shutdown().await;
}

#[tokio::test]
async fn same_base_admission_survives_an_ambiguous_submit_response() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 68).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let original = serde_json_canonicalizer::to_vec(&serde_json::json!({
        "unrelated": "preserved",
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(
            &seat_id,
            FakeApiState {
                fail_meta_submit_after_record_once: true,
                ..running_federation(0, Some(original.clone()))
            },
        )
        .await;
    let base = MetaConsensusBase::from_consensus(Some((0, &original)));

    let first = seat
        .submit_meta_field(
            base,
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Admitted B".to_owned()),
            None,
            NO_FEE_FLOOR,
        )
        .await;
    assert!(first.is_err(), "the fake withholds the success response");
    assert_eq!(fake.state().meta_submissions.len(), 1);

    assert!(matches!(
        seat.submit_meta_field(
            base,
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Conflicting A".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaTargetConflict)
    ));
    assert_eq!(fake.state().meta_submissions.len(), 1);

    seat.submit_meta_field(
        base,
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Admitted B".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("exact replay remains permitted after an ambiguous response");
    let state = fake.state();
    assert_eq!(state.meta_submissions.len(), 2);
    assert_eq!(state.meta_submissions[0], state.meta_submissions[1]);
    fleet.shutdown().await;
}

#[tokio::test]
async fn recurring_content_under_a_fresh_revision_stales_a_delayed_handler() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 69).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let original = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            FEDERATION_NAME_META_FIELD_KEY,
            serde_json::Value::String("Original O".to_owned()),
        ),
        (
            "unrelated",
            serde_json::Value::String("preserved".to_owned()),
        ),
    ]))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(original.clone())))
        .await;
    let original_base = MetaConsensusBase::from_consensus(Some((0, &original)));

    let release_a = Arc::new(tokio::sync::Notify::new());
    let delayed_a = tokio::spawn({
        let seat = seat.clone();
        let release_a = release_a.clone();
        async move {
            release_a.notified().await;
            seat.submit_meta_field(
                original_base,
                MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
                MetaFieldValue("Delayed A".to_owned()),
                None,
                NO_FEE_FLOOR,
            )
            .await
        }
    });

    seat.submit_meta_field(
        original_base,
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Newer B".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("O to B submits");
    let target_b = fake.state().meta_submissions[0].clone();
    let revision_b = fake.set_meta_consensus(Some(target_b.clone()));

    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((revision_b, &target_b))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Original O".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("B to exact O submits");
    assert_eq!(
        fake.state().meta_submissions[1],
        original,
        "the second adoption restores the exact original bytes"
    );
    fake.set_meta_consensus(Some(original));

    // The board returned to byte-exact O, but under a fresh consensus
    // revision: the delayed handler's old-occurrence base no longer names
    // live consensus, so it is refused as an ordinary stale base — before,
    // and instead of, any admission-map consultation.
    release_a.notify_one();
    assert!(matches!(
        delayed_a.await.unwrap(),
        Err(SeatVerbError::MetaConsensusChanged)
    ));
    assert_eq!(
        fake.state().meta_submissions.len(),
        2,
        "a delayed handler from an earlier occurrence casts no late vote"
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn superseded_pin_is_discarded_when_the_base_moves() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 72).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let original = serde_json_canonicalizer::to_vec(&serde_json::json!({
        "unrelated": "preserved",
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(original.clone())))
        .await;

    // Pin the first occurrence to target one.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &original))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("First Target".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("the first occurrence admits its target");
    let adopted = fake.state().meta_submissions[0].clone();
    let revision = fake.set_meta_consensus(Some(adopted.clone()));

    // The base moved: the old pin is for an occurrence that can never recur,
    // so a different target on the live occurrence is admitted, not
    // conflicted against the dead pin.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((revision, &adopted))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Second Target".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("a superseded pin does not fence the live occurrence");
    assert_eq!(fake.state().meta_submissions.len(), 2);

    // The replacement pin is live: equivocation on the same occurrence is
    // still conflicted, and exact replay still passes.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::from_consensus(Some((revision, &adopted))),
            MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
            MetaFieldValue("Third Target".to_owned()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaTargetConflict)
    ));
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((revision, &adopted))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Second Target".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("exact replay of the live pin remains permitted");
    let submissions = fake.state().meta_submissions;
    assert_eq!(submissions.len(), 3);
    assert_eq!(submissions[1], submissions[2]);
    fleet.shutdown().await;
}

#[tokio::test]
async fn revert_then_depart_in_a_new_direction_does_not_wedge() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 71).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let state_a = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            FEDERATION_NAME_META_FIELD_KEY,
            serde_json::Value::String("Name A".to_owned()),
        ),
        (
            "unrelated",
            serde_json::Value::String("preserved".to_owned()),
        ),
    ]))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(state_a.clone())))
        .await;

    // Rename A -> B: admits target B for A's first occurrence.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &state_a))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Name B".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("A to B submits");
    let state_b = fake.state().meta_submissions[0].clone();
    let revision_b = fake.set_meta_consensus(Some(state_b.clone()));

    // Revert B -> A: consensus returns to byte-exact A under a fresh revision.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((revision_b, &state_b))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Name A".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("B back to exact A submits");
    assert_eq!(fake.state().meta_submissions[1], state_a);
    let revision_a_again = fake.set_meta_consensus(Some(state_a.clone()));

    // Depart in a new direction, A -> C. Content A recurred, but this is a
    // fresh occurrence with a fresh base, so the old admission (A's first
    // occurrence -> B) cannot pin it: ordinary do/undo/redo-differently must
    // never wedge until processes restart.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((revision_a_again, &state_a))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Name C".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("recurred A departs toward C without a pinned-target refusal");
    let submissions = fake.state().meta_submissions;
    assert_eq!(submissions.len(), 3);
    let adopted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&submissions[2]).unwrap();
    assert_eq!(
        adopted.get(FEDERATION_NAME_META_FIELD_KEY),
        Some(&serde_json::Value::String("Name C".to_owned()))
    );
    assert_eq!(
        adopted.get("unrelated"),
        Some(&serde_json::Value::String("preserved".to_owned()))
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn formation_meta_requires_paired_endpoint_proof_identity_and_key() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 71).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let directory = fixture_directory_bound_to(
        &fixture_client_config(),
        0,
        &fleet.identity().derive_service_nostr_keys(),
    );
    let bindings = formation_seat_bindings(&directory);

    // A proof lifted from another seat: signed by a genuine endpoint key, but
    // over that seat's attestation digest rather than this one's.
    let mut wrong_peer = bindings.clone();
    wrong_peer[1].endpoint_proof = wrong_peer[0].endpoint_proof.clone();
    assert!(matches!(
        seat.propose_formation_meta(
            MetaConsensusBase::Absent,
            wrong_peer,
            fee_account(0x30),
            1_500,
            ordinary_fees(),
            guardian_verification_fee_account(),
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));

    let mut wrong_key = bindings.clone();
    wrong_key[1].endpoint_proof.signature = iroh_base_035::SecretKey::from_bytes(&[0x7f; 32])
        .sign(
            &fedi_decentralized_domain::MgSeatBindings::parse_canonical(&directory)
                .unwrap()
                .seat_bindings()[1]
                .attestation
                .seat_endpoint_proof_message()
                .unwrap(),
        )
        .to_bytes()
        .to_vec();
    assert!(matches!(
        seat.propose_formation_meta(
            MetaConsensusBase::Absent,
            wrong_key,
            fee_account(0x30),
            1_500,
            ordinary_fees(),
            guardian_verification_fee_account(),
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));
    assert!(fake.state().meta_submissions.is_empty());

    seat.propose_formation_meta(
        MetaConsensusBase::Absent,
        bindings,
        fee_account(0x30),
        1_500,
        ordinary_fees(),
        guardian_verification_fee_account(),
    )
    .await
    .unwrap();
    let submissions = fake.state().meta_submissions;
    assert_eq!(submissions.len(), 1);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&submissions[0]).unwrap();
    assert_eq!(
        submitted.get(fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY),
        Some(&serde_json::Value::String(directory))
    );
    assert_eq!(
        submitted.get(crate::guardian_fee::SEND_PPM_META_KEY),
        Some(&serde_json::Value::String("1500".to_owned()))
    );
    assert!(submitted.contains_key(crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY));
    fleet.shutdown().await;
}

#[tokio::test]
async fn formation_meta_rejects_rate_below_floor_before_child_access() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 72).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let baseline = fake.state();

    assert!(matches!(
        seat.propose_formation_meta(
            MetaConsensusBase::Absent,
            vec![],
            fee_account(0x30),
            1_499,
            ordinary_fees(),
            guardian_verification_fee_account(),
        )
        .await,
        Err(SeatVerbError::MetaValueInvalid)
    ));
    let state = fake.state();
    assert_eq!(state.client_config_calls, baseline.client_config_calls);
    assert_eq!(state.meta_consensus_calls, baseline.meta_consensus_calls);
    fleet.shutdown().await;
}

#[tokio::test]
async fn formation_meta_distinguishes_an_already_published_directory() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 73).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let directory = fixture_directory_bound_to(
        &fixture_client_config(),
        0,
        &fleet.identity().derive_service_nostr_keys(),
    );
    let existing = serde_json::to_vec(&serde_json::json!({
        fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY: directory,
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;

    assert!(matches!(
        seat.propose_formation_meta(
            MetaConsensusBase::from_consensus(Some((0, &existing))),
            vec![],
            fee_account(0x30),
            5_000,
            NO_FEE_FLOOR,
            guardian_verification_fee_account(),
        )
        .await,
        Err(SeatVerbError::FormationMetaAlreadyPublished)
    ));
    assert!(fake.state().meta_submissions.is_empty());
    fleet.shutdown().await;
}

#[tokio::test]
async fn fee_and_metadata_proposals_cross_block_on_a_shared_admitted_base() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 70).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let original = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            crate::guardian_fee::SEND_PPM_META_KEY,
            serde_json::Value::String("5".to_owned()),
        ),
        (
            "unrelated",
            serde_json::Value::String("preserved".to_owned()),
        ),
    ]))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(original.clone())))
        .await;

    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &original))),
        MetaFieldKey(FEDERATION_NAME_META_FIELD_KEY.to_owned()),
        MetaFieldValue("Metadata First".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("the metadata mutation admits base O first");
    assert_eq!(fake.state().meta_submissions.len(), 1);

    // The fee verb commits to the same base O and shares the live target pin,
    // so its policy-valid but different whole-object target is the distinct
    // pinned refusal, not a stale base: fee and metadata proposals
    // cross-block until consensus moves or the process restarts.
    assert!(matches!(
        seat.submit_meta_field(
            MetaConsensusBase::from_consensus(Some((0, &original))),
            MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
            MetaFieldValue((42).to_string()),
            None,
            NO_FEE_FLOOR
        )
        .await,
        Err(SeatVerbError::MetaTargetConflict)
    ));
    assert_eq!(
        fake.state().meta_submissions.len(),
        1,
        "the cross-blocked fee proposal must never cast a conflicting vote"
    );
    fleet.shutdown().await;
}

#[tokio::test]
async fn set_meta_fee_rate_refuses_invalid_values_without_child_access() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 65).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let baseline = fake.state();

    for value in [
        "not-a-number".to_owned(),
        (crate::guardian_fee::MAX_SEND_PPM + 1).to_string(),
        "99".to_owned(),
    ] {
        assert!(matches!(
            seat.submit_meta_field(
                MetaConsensusBase::Absent,
                MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
                MetaFieldValue(value),
                None,
                published_fees(),
            )
            .await,
            Err(SeatVerbError::MetaValueInvalid)
        ));
    }
    let state = fake.state();
    assert_eq!(state.client_config_calls, baseline.client_config_calls);
    assert_eq!(state.meta_consensus_calls, baseline.meta_consensus_calls);
    assert!(state.meta_submissions.is_empty());
    fleet.shutdown().await;
}

#[tokio::test]
async fn seat_status_guardian_fee_reads_the_seat_without_a_wallet_client() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 66).await;
    let _seat = fleet.seat_by_id(&seat_id).unwrap();
    let ours = fleet.guardian_fee_account_descriptor(&seat_id);
    let guardian_verification_fee_account = guardian_verification_fee_account();
    let recipients = crate::guardian_fee::canonical_proposal(
        42,
        &guardian_fee_recipients(&ours),
        &fixture_guardians(&ours),
        &guardian_verification_fee_account,
    )
    .unwrap();
    let directory = guardian_fee_directory(&fixture_client_config(), &ours);
    let meta = serde_json::to_vec(&std::collections::BTreeMap::from([
        (
            fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY,
            serde_json::Value::String(directory),
        ),
        (
            crate::guardian_fee::SEND_PPM_META_KEY,
            serde_json::Value::String("42".to_owned()),
        ),
        (
            crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY,
            serde_json::Value::String(recipients),
        ),
    ]))
    .unwrap();
    let _fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(meta)))
        .await;

    let guardian_fee = crate::admin::read_seat_guardian_fee(&fleet, &seat_id).await;
    assert_eq!(guardian_fee["share_matches_policy"], true);
    assert_eq!(guardian_fee["send_ppm"], 42);
    assert_eq!(guardian_fee["our_weight"], 1);
    assert_eq!(guardian_fee["total_weight"], 9);
    assert!(guardian_fee.get("policy_error").is_none());
    fleet.shutdown().await;
}

#[tokio::test]
async fn guardian_fee_rate_update_preserves_partial_live_metadata() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 66).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let ours = fleet.guardian_fee_account_descriptor(&seat_id);
    // The live source is deliberately partial. SetMetaField owns only the
    // requested rate; it neither repairs nor rejects other consensus fields.
    let existing = serde_json::to_vec(&serde_json::json!({
        "fedi:guardian_fee_send_ppm": "5",
        "fedi:fman_seat_bindings": guardian_fee_directory(&fixture_client_config(), &ours),
        "fedi:welcome": "hello",
    }))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &existing))),
        MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
        MetaFieldValue("042".to_owned()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .expect("a rate write does not adjudicate the carried recipient field");

    let state = fake.state();
    assert_eq!(state.meta_submissions.len(), 1);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&state.meta_submissions[0]).unwrap();
    assert_eq!(
        submitted[crate::guardian_fee::SEND_PPM_META_KEY],
        serde_json::Value::String("042".to_owned()),
        "guardians on other releases vote for the value exactly as requested"
    );
    assert!(!submitted.contains_key(crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY));
    fleet.shutdown().await;
}

/// The published floor is enforced by this MG: a CLI-driven FA proposing
/// below it gets no vote.
#[tokio::test]
async fn guardian_fee_proposal_below_the_published_minimum_casts_no_vote() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 71).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let ours = fleet.guardian_fee_account_descriptor(&seat_id);
    let directory = guardian_fee_directory(&fixture_client_config(), &ours);
    let recipients = crate::guardian_fee::canonical_proposal(
        5,
        &guardian_fee_recipients(&ours),
        &fixture_guardians(&ours),
        &guardian_verification_fee_account(),
    )
    .unwrap();
    let existing = serde_json_canonicalizer::to_vec(&std::collections::BTreeMap::from([
        (
            fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY,
            serde_json::Value::String(directory),
        ),
        (
            crate::guardian_fee::SEND_PPM_META_KEY,
            serde_json::Value::String("5".to_owned()),
        ),
        (
            crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY,
            serde_json::Value::String(recipients),
        ),
    ]))
    .unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(existing.clone())))
        .await;
    let floor = fedi_decentralized_domain::DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM;

    for send_ppm in [0, floor - 1] {
        assert!(matches!(
            seat.submit_meta_field(
                MetaConsensusBase::from_consensus(Some((0, &existing))),
                MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
                MetaFieldValue((send_ppm).to_string()),
                None,
                published_fees()
            )
            .await,
            Err(SeatVerbError::MetaValueInvalid)
        ));
    }
    let refused = fake.state();
    assert!(
        refused.meta_submissions.is_empty(),
        "a sub-minimum proposal must never cast a guardian vote"
    );

    // Exactly at the floor is acceptable: the bound is inclusive.
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &existing))),
        MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
        MetaFieldValue((floor).to_string()),
        None,
        published_fees(),
    )
    .await
    .expect("a proposal at the published minimum is admitted");
    let state = fake.state();
    assert_eq!(state.meta_submissions.len(), 1);
    let submitted: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&state.meta_submissions[0]).unwrap();
    assert_eq!(submitted["fedi:guardian_fee_send_ppm"], floor.to_string());
    fleet.shutdown().await;
}

/// One proposal against one seat, over a meta map the fake serves in the
/// given byte order. The seat is fixed across calls on purpose: the account
/// id is derived per seat, so two seats could not vote for the same list and
/// comparing their submissions would prove nothing about canonicalization.
async fn canonical_guardian_fee_submission(
    fleet: &Fleet,
    seat_id: &SeatId,
    current: &[u8],
    directory: &str,
) -> Vec<u8> {
    let seat = fleet.seat_by_id(seat_id).unwrap();
    let ours = fleet.guardian_fee_account_descriptor(seat_id);
    let mut current_fields: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(current).unwrap();
    current_fields.insert(
        fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned(),
        serde_json::Value::String(directory.to_owned()),
    );
    current_fields.insert(
        crate::guardian_fee::SEND_PPM_META_KEY.to_owned(),
        serde_json::Value::String("5".to_owned()),
    );
    let recipients = crate::guardian_fee::canonical_proposal(
        5,
        &guardian_fee_recipients(&ours),
        &fixture_guardians(&ours),
        &guardian_verification_fee_account(),
    )
    .unwrap();
    current_fields.insert(
        crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY.to_owned(),
        serde_json::Value::String(recipients),
    );
    let current = serde_json::to_vec(&current_fields).unwrap();
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, Some(current.clone())))
        .await;
    seat.submit_meta_field(
        MetaConsensusBase::from_consensus(Some((0, &current))),
        MetaFieldKey(crate::guardian_fee::SEND_PPM_META_KEY.to_owned()),
        MetaFieldValue((42).to_string()),
        None,
        NO_FEE_FLOOR,
    )
    .await
    .unwrap();
    let submission = fake.state().meta_submissions.into_iter().next().unwrap();
    submission
}

#[tokio::test]
async fn guardian_fee_proposal_canonicalizes_meta_map_independent_of_input_order() {
    let temp = TempDir::new().unwrap();
    let fleet = open_fleet(
        config(&temp, 1, reserved_port_base(1)).await,
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 67).await;
    let directory = guardian_fee_directory(
        &fixture_client_config(),
        &fleet.guardian_fee_account_descriptor(&seat_id),
    );

    let first = canonical_guardian_fee_submission(
        &fleet,
        &seat_id,
        br#"{"fedi:welcome":"hello","other":"value"}"#,
        &directory,
    )
    .await;
    let second = canonical_guardian_fee_submission(
        &fleet,
        &seat_id,
        br#"{"other":"value","fedi:welcome":"hello"}"#,
        &directory,
    )
    .await;

    assert_eq!(first, second);
    fleet.shutdown().await;
}

/// Records what the durability gate published, and can be made to fail the
/// way a relay outage would.
struct FakeBackupSink {
    attempted: tokio::sync::watch::Sender<Option<crate::backup::SeatBackupDocument>>,
    published: std::sync::Mutex<Vec<crate::backup::SeatBackupDocument>>,
    archives: std::sync::Mutex<Vec<crate::backup::GuardianArchive>>,
    fails: std::sync::atomic::AtomicBool,
}

impl FakeBackupSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            attempted: tokio::sync::watch::channel(None).0,
            published: std::sync::Mutex::new(Vec::new()),
            archives: std::sync::Mutex::new(Vec::new()),
            fails: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn published(&self) -> Vec<crate::backup::SeatBackupDocument> {
        self.published.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl crate::backup::BackupSink for FakeBackupSink {
    async fn publish(&self, publication: &crate::backup::SeatPublication) -> anyhow::Result<()> {
        self.attempted
            .send_replace(Some(publication.document.clone()));
        if self.fails.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("relay is down");
        }
        if let Some(archive) = &publication.archive {
            self.archives.lock().unwrap().push(archive.clone());
        }
        self.published
            .lock()
            .unwrap()
            .push(publication.document.clone());
        Ok(())
    }

    fn format_version(&self) -> u32 {
        1
    }
}

/// Write the config files fedimintd leaves behind once DKG completes.
async fn write_guardian_config_files(config: &FleetConfig, seat_no: crate::facts::SeatNo) {
    let dir = seat_data_dir(&config.process, seat_no);
    tokio::fs::create_dir_all(&dir).await.unwrap();
    for (name, contents) in [
        ("private.json", r#"{"shares":"deadbeef"}"#),
        ("local.json", r#"{"api_bind":"127.0.0.1:1"}"#),
        ("consensus.json", r#"{"api_endpoints":{}}"#),
    ] {
        tokio::fs::write(dir.join(name), contents).await.unwrap();
    }
}

/// Run the ceremony for real against a fake in setup mode (it reaches
/// consensus on `start_dkg`). The archive's publication is gated on the
/// durable formed record, so a test that wants a guardian-carrying document
/// must complete a real session, not just fake an API already serving
/// consensus.
async fn run_test_dkg(fleet: &Fleet, fa_id: &FaId, seat_id: &SeatId) -> FakeSeatChildHandle {
    let _ = fa_id;
    fleet
        .form_fake_child(seat_id, FakeApiState::default())
        .await
}

/// Publication happens off every foreground path now, so a test that wants to
/// observe one waits for it instead of assuming the call that triggered it
/// also performed it.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never happened");
}

/// A seat directory left by a release before the plaintext layout converts
/// when the fleet opens, before anything reads or runs it — even with no
/// formed row, as when the ceremony's `ConfigPersisted` was lost and the
/// child's own already-configured recovery will form the seat later. One whose
/// private config this mnemonic cannot open stops the daemon instead of
/// running a guardian it could not back up.
#[tokio::test]
async fn opening_the_fleet_migrates_formed_seats_to_the_plaintext_layout() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 2, reserved_port_base(2)).await;
    config.process_spawner = SeatProcessSpawner::Fake(Arc::new(FakeSeatProcessSpawner::default()));
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 171).await;
    let seat_no = fleet.seat_by_id(&seat_id).unwrap().facts().seat_no;
    let api_auth = fleet.identity().derive_seat_keys(&seat_id).api_auth;
    fleet.shutdown().await;
    drop(fleet);

    let dir = seat_data_dir(&config.process, seat_no);
    tokio::fs::create_dir_all(&dir).await.unwrap();
    crate::test_support::write_legacy_layout(&dir, &api_auth, r#"{"shares":"legacy"}"#).await;

    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let archive = crate::backup::read_guardian_archive(&dir)
        .await
        .unwrap()
        .expect("the plaintext layout is in place before the fleet is up");
    assert_eq!(archive.private_json, r#"{"shares":"legacy"}"#);
    assert!(!dir.join("private.encrypt").exists());
    assert!(
        dir.join("private.encrypt.old").exists(),
        "legacy files are set aside, not deleted"
    );
    fleet.shutdown().await;
    drop(fleet);

    // The same seat, written under a credential this mnemonic does not derive.
    tokio::fs::remove_file(dir.join("private.json"))
        .await
        .unwrap();
    crate::test_support::write_legacy_layout(&dir, "someone-elses-password", r#"{"shares":"x"}"#)
        .await;
    let Err(error) = open_fleet(config, Arc::new(NoWallet)).await else {
        panic!("a config this mnemonic cannot open must refuse to start");
    };
    assert!(
        format!("{error:#}").contains("unreadable or does not belong"),
        "refusal names the migration: {error:#}"
    );
    assert!(
        dir.join("private.encrypt").exists(),
        "a refused directory is untouched"
    );
}

async fn fleet_with_backup(config: FleetConfig, sink: Arc<FakeBackupSink>) -> Fleet {
    Fleet::open_with_wallet(
        Db::open(&config.process.data_root).await.unwrap(),
        config,
        async |_| Ok(Arc::new(NoWallet) as _),
        async |_| Ok(sink as _),
    )
    .await
    .unwrap()
}

/// The relay is the MG's second copy, not a prerequisite for its function.
/// A wedged relay must cost a formed seat nothing: the invite code is public
/// information every peer already serves, and withholding this guardian's copy
/// would break the FA without protecting anyone.
#[tokio::test]
async fn a_wedged_relay_never_withholds_an_invite_code() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let sink = FakeBackupSink::new();
    let fleet = fleet_with_backup(config.clone(), sink.clone()).await;
    let (fa_id, seat_id) = create_free_seat(&fleet, 41).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();

    // Creating the seat queues one document, long before DKG: it carries the
    // seat's facts but no guardian config yet.
    eventually("the creation document is published", || {
        sink.published().len() == 1
    })
    .await;
    assert!(sink.published()[0].guardian.is_none());

    let _fake = run_test_dkg(&fleet, &fa_id, &seat_id).await;
    write_guardian_config_files(&config, seat.facts().seat_no).await;
    sink.fails.store(true, std::sync::atomic::Ordering::SeqCst);

    assert_eq!(
        seat.invite_code().await.unwrap(),
        InviteCode("fed11-fake-invite".to_owned())
    );
    let report = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let report = seat.report().await.unwrap();
            if matches!(
                report,
                SeatReport::Active {
                    phase: SeatPhase::Running { .. },
                    health: SeatHealth::Healthy,
                }
            ) {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watchdog observes the running fake");
    assert_eq!(
        report,
        SeatReport::Active {
            phase: SeatPhase::Running {
                invite_code: InviteCode("fed11-fake-invite".to_owned())
            },
            health: SeatHealth::Healthy,
        }
    );

    // The seat stayed queued the whole time, so the config-carrying document
    // lands under its own steam once the relay is back.
    sink.fails.store(false, std::sync::atomic::Ordering::SeqCst);
    eventually("the retry lands the config-carrying document", || {
        sink.published()
            .last()
            .is_some_and(|document| document.guardian.is_some())
    })
    .await;
    let published = sink.published();
    assert_eq!(published.last().unwrap().seat_id, seat_id);
    // The document names the archive published beside it. The invite is not
    // asserted here: publications converge rather than being atomic, so the
    // first document carrying an archive may predate the invite's record.
    let digest = &published
        .last()
        .unwrap()
        .guardian
        .as_ref()
        .unwrap()
        .archive_sha256;
    assert_eq!(
        digest.len(),
        64,
        "an archive digest, not a placeholder: {digest}"
    );
}

/// A seat running consensus with no config on disk: the publisher holds the
/// document back — a seat that looks backed up while its shares exist only on
/// one disk is the failure this refusal exists for — but it holds *only* the
/// publication. The seat serves its invite as usual.
#[tokio::test]
async fn a_missing_guardian_archive_holds_the_publication_not_the_seat() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let sink = FakeBackupSink::new();
    let fleet = fleet_with_backup(config.clone(), sink.clone()).await;
    let (fa_id, seat_id) = create_free_seat(&fleet, 42).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    eventually("the creation document is published", || {
        sink.published().len() == 1
    })
    .await;
    // A real ceremony with no config files written: the observation records,
    // the archive does not exist, and the refusal must hold the publication.
    let _fake = run_test_dkg(&fleet, &fa_id, &seat_id).await;

    let invite = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(invite) = seat.invite_code().await {
                return invite;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ConfigPersisted records the invite without a read-side fallback");
    assert_eq!(invite, InviteCode("fed11-fake-invite".to_owned()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let published = sink.published();
    assert_eq!(published.len(), 1, "no config-less document was published");
    assert!(published[0].guardian.is_none());
}

/// A formed seat's document must carry everything a restore cannot rederive:
/// the federation it guards (probe-derived and otherwise nowhere durable), the
/// guard that makes `RestartDKG` refuse, and — once retired — the tombstone
/// that stops a restore resurrecting it.
#[tokio::test]
async fn a_formed_seats_document_carries_its_federation_guard_and_tombstone() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 1, reserved_port_base(1)).await;
    let sink = FakeBackupSink::new();
    let fleet = fleet_with_backup(config.clone(), sink.clone()).await;
    let (fa_id, seat_id) = create_free_seat(&fleet, 44).await;
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    let _fake = run_test_dkg(&fleet, &fa_id, &seat_id).await;

    write_guardian_config_files(&config, seat.facts().seat_no).await;
    // The probe that observes consensus records the federation invite and then
    // queues the document, so drive probes until a document carrying both
    // lands. Publications converge rather than being atomic with the writes
    // they describe: a publication already in flight when the invite was
    // recorded carries the config without it, and the mark republishes.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let _ = seat.invite_code().await;
            if sink.published().last().is_some_and(|document| {
                document
                    .guardian
                    .as_ref()
                    .is_some_and(|config| config.federation_invite.is_some())
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the formed document is published");

    let formed = sink.published().pop().unwrap();
    let guardian = formed.guardian.as_ref().unwrap();
    assert_eq!(
        guardian.federation_invite,
        Some(InviteCode("fed11-fake-invite".to_owned())),
        "the digest is useless without the federation it belongs to"
    );
    // No ceremony state is carried: the presence of a guardian archive is
    // itself the record that consensus was observed, because the publisher
    // names one only once it exists. A restore reads the `RestartDKG` guard
    // off that.
    assert_eq!(formed.decommissioned_at_ms, None);

    // Retiring the seat republishes, so a restore does not bring it back.
    assert!(fleet.decommission_seat(&seat_id).await.unwrap());
    eventually("the tombstone is published", || {
        sink.published()
            .last()
            .is_some_and(|document| document.decommissioned_at_ms.is_some())
    })
    .await;
    let retired = sink.published().pop().unwrap();
    assert!(retired.decommissioned_at_ms.is_some());
    assert_eq!(
        retired.guardian.as_ref().unwrap().federation_invite,
        guardian.federation_invite,
        "the tombstone republish must not drop what earlier publications recorded"
    );
}

/// Backup events are addressable: each publication *replaces* the last at the
/// same coordinate. So the invite gate's document has to carry the payment the
/// creation-time one recorded — a partial republish here would erase the FA's
/// money from the only off-site copy of it, and erase it precisely at the
/// moment the seat became worth recovering.
#[tokio::test]
async fn a_later_publication_never_drops_a_seats_payment() {
    let temp = TempDir::new().unwrap();
    let config = config(&temp, 2, reserved_port_base(2)).await;
    let sink = FakeBackupSink::new();
    let wallet = Arc::new(GatedRefundWallet::settling(ClaimOutcome::Success));
    let fleet = Fleet::open_with_wallet(
        Db::open(&config.process.data_root).await.unwrap(),
        config.clone(),
        async |_| Ok(wallet.clone() as _),
        async |_| Ok(sink.clone() as _),
    )
    .await
    .unwrap();

    let input = current_input(&fleet, 45, far_future(), 1_000, 45).await;
    let fa_id = input.fa_id;
    let commitment = fleet
        .create_seat(input, commitment(45), refusal_commitment(45))
        .await
        .unwrap();
    let seat_id = committed_seat_id(&commitment);
    let seat = fleet.seat_by_id(&seat_id).unwrap();
    eventually("the creation document is published", || {
        !sink.published().is_empty()
    })
    .await;
    let paid = sink.published().pop().unwrap();
    assert!(paid.payment.is_some());

    let _fake = run_test_dkg(&fleet, &fa_id, &seat_id).await;
    write_guardian_config_files(&config, seat.facts().seat_no).await;
    let _ = seat.invite_code().await;
    eventually("the formed document is published", || {
        sink.published()
            .last()
            .is_some_and(|document| document.guardian.is_some())
    })
    .await;

    let formed = sink.published().pop().unwrap();
    assert!(formed.guardian.is_some());
    assert_eq!(
        formed.payment, paid.payment,
        "the invite gate's document must still carry the accepted payment"
    );
}
#[path = "fleet/callback.rs"]
mod callback;

/// A feature policy with this Aleph idle round delay.
fn idle_round_policy(delay_ms: Option<u64>) -> fedi_decentralized_domain::AdmittedFeaturePolicy {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
    });
    if let Some(delay_ms) = delay_ms {
        content["aleph_idle_round_delay_ms"] = delay_ms.into();
    }
    fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
        content.to_string().as_bytes(),
    )
    .expect("test policy parses")
    .features()
    .clone()
}

/// The Aleph idle round delay of each features frame `fake` received, once
/// there are `count`.
async fn idle_round_frames_reach(fake: &FakeSeatChildHandle, count: usize) -> Vec<Option<u64>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frames = fake.state().features;
            if frames.len() >= count {
                return frames
                    .into_iter()
                    .map(|features| features.aleph_idle_round_delay_ms)
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the seat sends the switches")
}

#[tokio::test]
async fn seats_follow_the_published_aleph_idle_round_delay_across_restarts() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    let invite = fixture_invite_code(&fixture_client_config(), 0);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![],
        vec![FakeDkgStep::Message(ChildMessage::Hello {
            proto: PROTOCOL_VERSION,
            code_version: "fake-fedimintd".to_owned(),
            state: ChildState::AlreadyConfigured {
                invite_code: invite,
            },
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let (policy, policy_rx) = tokio::sync::watch::channel(None);
    config.fedimintd_features_policy = policy_rx;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 133).await;
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;

    // Without a policy the child gets the normal pace once its consensus
    // starts.
    assert_eq!(idle_round_frames_reach(&fake, 1).await, vec![None]);

    // A policy without a delay changes nothing, so nothing more is sent.
    policy.send_replace(Some(idle_round_policy(None)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.state().features.len(), 1);

    // Each change, including one between two delays, reaches the running
    // child.
    policy.send_replace(Some(idle_round_policy(Some(700))));
    assert_eq!(
        idle_round_frames_reach(&fake, 2).await,
        vec![None, Some(700)]
    );
    policy.send_replace(Some(idle_round_policy(Some(900))));
    assert_eq!(
        idle_round_frames_reach(&fake, 3).await,
        vec![None, Some(700), Some(900)]
    );
    policy.send_replace(Some(idle_round_policy(None)));
    assert_eq!(
        idle_round_frames_reach(&fake, 4).await,
        vec![None, Some(700), Some(900), None]
    );

    // A replacement child gets the current delay when its consensus starts.
    policy.send_replace(Some(idle_round_policy(Some(900))));
    assert_eq!(
        idle_round_frames_reach(&fake, 5).await,
        vec![None, Some(700), Some(900), None, Some(900)]
    );
    let spawns = spawner.spawn_count();
    fake.exit(1);
    tokio::time::timeout(EVENTUALLY, async {
        while spawner.spawn_count() == spawns {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exited child is replaced");
    let replacement = fleet
        .configure_fake_child(&seat_id, running_federation(0, None))
        .await;
    assert_eq!(
        idle_round_frames_reach(&replacement, 1).await,
        vec![Some(900)]
    );
    fleet.shutdown().await;
}

/// A feature policy with these extra content fields.
fn feature_policy(fields: serde_json::Value) -> fedi_decentralized_domain::AdmittedFeaturePolicy {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [],
        "telemetry_registration_url": "https://push.fedi.example/v1/telemetry/registrations",
    });
    content
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(
        content.to_string().as_bytes(),
    )
    .expect("test policy parses")
    .features()
    .clone()
}

/// A restarted MG must start its seats with the retained policy's switches,
/// not the defaults, so a child builds its first iroh endpoint with the
/// policy's timeouts.
#[tokio::test]
async fn reopened_fleet_starts_its_seats_with_the_policy_switches() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let invite = fixture_invite_code(&fixture_client_config(), 0);
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![
        vec![],
        vec![FakeDkgStep::Message(ChildMessage::Hello {
            proto: PROTOCOL_VERSION,
            code_version: "fake-fedimintd".to_owned(),
            state: ChildState::AlreadyConfigured {
                invite_code: invite,
            },
        })],
    ]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config.clone(), Arc::new(NoWallet))
        .await
        .unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 136).await;
    fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    assert_eq!(spawner.start_features(), vec![Features::default()]);
    fleet.shutdown().await;
    drop(fleet);

    let (_policy, policy_rx) = tokio::sync::watch::channel(Some(feature_policy(
        serde_json::json!({ "iroh_legacy_timeouts": true }),
    )));
    config.fedimintd_features_policy = policy_rx;
    let reopened = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawner.spawn_count() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the reopened fleet respawns the seat");
    assert_eq!(
        spawner.start_features()[1],
        Features {
            iroh_legacy_timeouts: true,
            ..Features::default()
        }
    );
    reopened.shutdown().await;
}

/// A running child takes every policy change as a frame, without a restart;
/// its replacement starts with the changed switches.
#[tokio::test]
async fn seats_take_switches_live_and_start_with_them_at_respawn() {
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    config.respawn.initial_backoff = Duration::from_millis(10);
    let invite = fixture_invite_code(&fixture_client_config(), 0);
    let hello = vec![FakeDkgStep::Message(ChildMessage::Hello {
        proto: PROTOCOL_VERSION,
        code_version: "fake-fedimintd".to_owned(),
        state: ChildState::AlreadyConfigured {
            invite_code: invite,
        },
    })];
    let spawner = Arc::new(FakeSeatProcessSpawner::scripted([vec![vec![], hello]]));
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let (policy, policy_rx) = tokio::sync::watch::channel(Some(feature_policy(
        serde_json::json!({ "iroh_legacy_timeouts": true }),
    )));
    config.fedimintd_features_policy = policy_rx;
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (_, seat_id) = create_free_seat(&fleet, 135).await;
    let fake = fleet
        .form_fake_child(&seat_id, running_federation(0, None))
        .await;
    let legacy_iroh = Features {
        iroh_legacy_timeouts: true,
        ..Features::default()
    };
    assert_eq!(spawner.start_features().last(), Some(&legacy_iroh));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.state().features.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the seat sends the switches once consensus starts");
    assert_eq!(fake.state().features, vec![legacy_iroh.clone()]);

    // A change, here turning the iroh timeouts off and the vote delay on,
    // reaches the running child as a frame and does not restart it.
    let spawns = spawner.spawn_count();
    let vote_delay = Features {
        walletv2_legacy_vote_delay: true,
        ..Features::default()
    };
    policy.send_replace(Some(feature_policy(
        serde_json::json!({ "walletv2_legacy_vote_delay": true }),
    )));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.state().features.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the change reaches the running child");
    assert_eq!(fake.state().features[1], vote_delay);
    assert_eq!(spawner.spawn_count(), spawns);

    // So does the sequential p2p reads kill switch.
    let sequential_reads = Features {
        walletv2_legacy_vote_delay: true,
        p2p_sequential_frame_reads: true,
        ..Features::default()
    };
    policy.send_replace(Some(feature_policy(serde_json::json!({
        "walletv2_legacy_vote_delay": true,
        "p2p_sequential_frame_reads": true,
    }))));
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.state().features.len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the kill switch reaches the running child");
    assert_eq!(fake.state().features[2], sequential_reads);
    assert_eq!(spawner.spawn_count(), spawns);

    // The replacement child starts with the changed switches.
    fake.exit(1);
    tokio::time::timeout(EVENTUALLY, async {
        while spawner.spawn_count() == spawns {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exited child is replaced");
    assert_eq!(spawner.start_features().last(), Some(&sequential_reads));
    fleet.shutdown().await;
}
#[path = "fleet/payout.rs"]
mod payout;

async fn wait_for_spawns(spawner: &FakeSeatProcessSpawner, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawner.spawn_count() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} of {count} spawns", spawner.spawn_count()));
}

/// A seat runtime switch stops every seat's child and starts it again under
/// the new runtime, in the running daemon; switching to the runtime in
/// force does nothing, and no switch runs after shutdown.
#[tokio::test]
async fn a_seat_runtime_switch_restarts_every_child_in_the_running_daemon() {
    use fedi_decentralized_domain::SeatRuntime;

    use crate::seat_runtime::Switched;
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 2, reserved_port_base(2)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    create_free_seat(&fleet, 150).await;
    create_free_seat(&fleet, 151).await;
    wait_for_spawns(&spawner, 2).await;

    assert_eq!(
        fleet
            .switch_seat_runtime(SeatRuntime::SingleProcess)
            .await
            .unwrap(),
        Switched::Done
    );
    wait_for_spawns(&spawner, 4).await;
    assert_eq!(
        fleet
            .switch_seat_runtime(SeatRuntime::SingleProcess)
            .await
            .unwrap(),
        Switched::Already
    );
    assert_eq!(
        fleet
            .switch_seat_runtime(SeatRuntime::PerProcess)
            .await
            .unwrap(),
        Switched::Done
    );
    wait_for_spawns(&spawner, 6).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        spawner.spawn_count(),
        6,
        "each switch starts each child once"
    );

    fleet.shutdown().await;
    assert_eq!(
        fleet
            .switch_seat_runtime(SeatRuntime::SingleProcess)
            .await
            .unwrap(),
        Switched::Closed
    );
}

/// A seat whose DKG runs refuses a seat runtime switch: its ceremony keeps
/// its child, and the runtime stays as it was.
#[tokio::test]
async fn a_seat_in_dkg_refuses_a_seat_runtime_switch() {
    use fedi_decentralized_domain::SeatRuntime;

    use crate::seat_runtime::Switched;
    let temp = TempDir::new().unwrap();
    let mut config = config(&temp, 1, reserved_port_base(1)).await;
    let spawner = Arc::new(FakeSeatProcessSpawner::default());
    config.process_spawner = SeatProcessSpawner::Fake(spawner.clone());
    let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
    let (fa_id, seat_id) = create_free_seat(&fleet, 152).await;
    let codes = scripted_dkg_codes(&fleet, &fa_id, &seat_id).await;
    start_dkg(&fleet, &fa_id, &seat_id, &codes).await.unwrap();
    let spawns = spawner.spawn_count();

    assert_eq!(
        fleet
            .switch_seat_runtime(SeatRuntime::SingleProcess)
            .await
            .unwrap(),
        Switched::Refused
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(spawner.spawn_count(), spawns);
    assert!(matches!(
        start_dkg(&fleet, &fa_id, &seat_id, &codes).await,
        Err(SeatVerbError::WrongState {
            status: ServiceStatus::DkgInProcess
        })
    ));
    assert_eq!(fleet.placed.lock().await.runtime, SeatRuntime::PerProcess);
    fleet.shutdown().await;
}

/// Only a seat its operator gave away, in a federation with the BYO marker,
/// may vote for a rate below the ordinary floor, and it votes for Fedi's
/// minimum in the same object.
#[tokio::test]
async fn a_byo_seat_votes_for_a_low_rate_and_fedis_minimum_together() {
    use fedi_decentralized_service_manifold_guardian::{FEDI_MIN_FEE_META_FIELD_KEY, FediMinFee};

    let rate_key = crate::guardian_fee::SEND_PPM_META_KEY;
    let minimum = FediMinFee::new(guardian_verification_fee_account().id(), 100)
        .canonical_string()
        .unwrap();
    for (given_away, marked) in [(true, true), (true, false), (false, true)] {
        let temp = TempDir::new().unwrap();
        let config = config(&temp, 1, reserved_port_base(1)).await;
        let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
        let seat_id = if given_away {
            create_grant_seat(&fleet, 72).await
        } else {
            create_free_seat(&fleet, 72).await.1
        };
        let seat = fleet.seat_by_id(&seat_id).unwrap();
        let ours = fleet.guardian_fee_account_descriptor(&seat_id);
        let client_config = if marked {
            fixture_client_config_with_fedi_social()
        } else {
            fixture_client_config()
        };
        let recipients = crate::guardian_fee::canonical_proposal(
            5_000,
            &guardian_fee_recipients(&ours),
            &fixture_guardians(&ours),
            &guardian_verification_fee_account(),
        )
        .unwrap();
        let formed = serde_json_canonicalizer::to_vec(&serde_json::json!({
            "fedi:fman_seat_bindings": guardian_fee_directory(&client_config, &ours),
            "fedi:guardian_fee_send_ppm": "5000",
            "fedi:guardian_fee_remittance_account": recipients,
        }))
        .unwrap();
        let fake = fleet
            .form_fake_child(
                &seat_id,
                FakeApiState {
                    consensus_running: true,
                    invite_code: Some(fixture_invite_code(&client_config, 0)),
                    client_config: Some(serde_json::to_value(&client_config).unwrap()),
                    meta_consensus: Some(formed.clone()),
                    ..Default::default()
                },
            )
            .await;
        let submit = |key: &str, value: String| {
            seat.submit_meta_field(
                MetaConsensusBase::from_consensus(Some((0, &formed))),
                MetaFieldKey(key.to_owned()),
                MetaFieldValue(value),
                Some(100),
                published_fees(),
            )
        };

        // The minimum is never the FA's to write.
        assert!(matches!(
            submit(FEDI_MIN_FEE_META_FIELD_KEY, minimum.clone()).await,
            Err(SeatVerbError::MetaKeyRefused)
        ));
        let lowered = submit(rate_key, "100".to_owned()).await;
        let votes = fake.state().meta_submissions;
        if given_away && marked {
            lowered.expect("a BYO seat admits Fedi's minimum rate");
            assert_eq!(votes.len(), 1);
            let fields: serde_json::Value = serde_json::from_slice(&votes[0]).unwrap();
            assert_eq!(fields[rate_key], "100");
            assert_eq!(fields[FEDI_MIN_FEE_META_FIELD_KEY], minimum);
            assert_eq!(
                fields["fedi:guardian_fee_remittance_account"], recipients,
                "the formation-owned recipient list is untouched"
            );
        } else {
            assert!(matches!(lowered, Err(SeatVerbError::MetaValueInvalid)));
            assert!(votes.is_empty());
        }
        fleet.shutdown().await;
    }
}

/// Formation records no minimum, so it refuses a rate that would leave Fedi
/// below it, except for the default rate that every new federation starts at.
#[tokio::test]
async fn formation_refuses_a_rate_that_underpays_fedi() {
    use fedi_decentralized_service_manifold_guardian::FEDI_MIN_FEE_META_FIELD_KEY;

    // Four guardians: Fedi's weighted share is 166 ppm at a rate of 1,500, and
    // 555 at 5,000.
    for (send_ppm, min_fedi_fee_ppm, admitted) in [
        (1_499, 100, false),
        (1_500, 100, true),
        (1_500, 300, false),
        (5_000, 600, true),
    ] {
        let temp = TempDir::new().unwrap();
        let config = config(&temp, 1, reserved_port_base(1)).await;
        let fleet = open_fleet(config, Arc::new(NoWallet)).await.unwrap();
        // The ordinary floor holds for a given-away seat too.
        let seat_id = create_grant_seat(&fleet, 74).await;
        let seat = fleet.seat_by_id(&seat_id).unwrap();
        let fake = fleet
            .form_fake_child(&seat_id, running_federation(0, None))
            .await;
        let directory = fixture_directory_bound_to(
            &fixture_client_config(),
            0,
            &fleet.identity().derive_service_nostr_keys(),
        );
        let result = seat
            .propose_formation_meta(
                MetaConsensusBase::Absent,
                formation_seat_bindings(&directory),
                fee_account(0x30),
                send_ppm,
                crate::guardian_fee::FeeRequirements {
                    min_fedi_fee_ppm,
                    ..published_fees()
                },
                guardian_verification_fee_account(),
            )
            .await;
        let votes = fake.state().meta_submissions;
        if admitted {
            result.unwrap();
            let fields: std::collections::BTreeMap<String, serde_json::Value> =
                serde_json::from_slice(&votes[0]).unwrap();
            assert_eq!(fields["fedi:guardian_fee_send_ppm"], send_ppm.to_string());
            assert!(!fields.contains_key(FEDI_MIN_FEE_META_FIELD_KEY));
        } else {
            assert!(matches!(result, Err(SeatVerbError::MetaValueInvalid)));
            assert!(votes.is_empty());
        }
        fleet.shutdown().await;
    }
}
