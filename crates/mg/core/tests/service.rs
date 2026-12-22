use fedi_decentralized_service_manifold_guardian::{
    CreateSeatOutcome, DkgCompletionCallback, FaId, FederationName, FederationSize, GatewayApiUrl,
    GetDkgCodeRequest, GetFedimintStatsRequest, GetInviteCodeRequest, GetPeerAttestationRequest,
    GetQuoteRequest, GetQuoteResponse, GetStatusRequest, GuardianCode, GuardianFeeAccount,
    MetaConsensusBase, MetaFieldKey, MetaFieldValue, OfferEpoch, Plan, ProposeFormationMetaRequest,
    RefusalReason, RegisterGatewayRequest, RestartDkgRequest, SeatGrantLabel, SeatGrantNonce,
    SeatId, SeatTransferGrant, SetMetaFieldRequest, StartDkgRequest, TransferSeatRequest,
};
use tempfile::TempDir;

use super::*;
use crate::fleet::FleetConfig;
use crate::push_callback::{PushGatewayOrigin, PushGatewayOriginPolicy};
use crate::seat_process::SeatProcessSpawner;
use crate::seat_process::fake::{
    FakeApiState, block_forever, reserved_port_base, write_fake_fedimintd,
};
use crate::seat_process::{BitcoindConfig, RespawnPolicy, SeatProcessConfig};
use crate::seat_readiness::{ReadinessOutcome, ReadinessReport};
use crate::wallet::NoWallet;
use fedi_decentralized_service_manifold_guardian::DkgCompletionCallbackInput;

async fn rpc(temp: &TempDir) -> ManifoldGuardianRpc {
    rpc_with_config(temp, None, None).await
}

async fn rpc_with_config(
    temp: &TempDir,
    guardian_verification_fee_account: Option<Account>,
    push_gateway_origin: Option<PushGatewayOrigin>,
) -> ManifoldGuardianRpc {
    rpc_with_network(
        temp,
        guardian_verification_fee_account,
        push_gateway_origin,
        bitcoin::Network::Regtest,
    )
    .await
}

async fn rpc_with_network(
    temp: &TempDir,
    guardian_verification_fee_account: Option<Account>,
    push_gateway_origin: Option<PushGatewayOrigin>,
    bitcoin_network: bitcoin::Network,
) -> ManifoldGuardianRpc {
    // A fleet opens against an identity onboarding already chose; nothing
    // mints one on open.
    let db = crate::db::Db::open(temp.path()).await.unwrap();
    crate::onboarding::onboard_as_new(&db).await.unwrap();
    db.complete_onboarding_for_test(Some(1)).await.unwrap();

    let fleet = Fleet::open(
        db,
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
            first_port_base: reserved_port_base(1),
            setup_payments_configured: true,
            guardian_verification_fee_account,
            respawn: RespawnPolicy::default(),
            // Tests hold the relay down and watch the retry land; a
            // production cadence would only make them slow.
            backup_scan_interval: std::time::Duration::from_millis(10),
            push_gateway_origin,
            push_callback_retry_interval: std::time::Duration::from_millis(10),
            completion_callback_invoker: Arc::new(crate::push_callback::TestCallbackInvoker),
            process: SeatProcessConfig {
                data_root: temp.path().to_owned(),
                fedimintd: write_fake_fedimintd(temp.path(), &block_forever()).await,
                bitcoin_network,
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
        },
        Arc::new(NoWallet),
    )
    .await
    .unwrap();
    fleet
        .set_seat_readiness(ReadinessReport {
            checked_at_ms: 1,
            relay: ReadinessOutcome::Pass,
            discovery: ReadinessOutcome::Pass,
            bitcoin: ReadinessOutcome::Pass,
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
        })
        .await
        .unwrap();
    fleet.set_offered_price(Some(TEST_PRICE)).await.unwrap();
    ManifoldGuardianRpc::new(
        Arc::new(fleet),
        tokio::sync::watch::channel(None).1,
        tokio::sync::watch::channel(None).1,
    )
}

/// The offer these tests quote against: priced at zero, so a quote needs no
/// payment federation and no wallet.
const TEST_PRICE: Msats = Msats(0);

fn test_plan() -> Plan {
    Plan::InfiniteBestEffort {
        price_msats: TEST_PRICE.0,
    }
}

async fn rpc_with_owned_seat(
    temp: &TempDir,
    guardian_verification_fee_account: Option<Account>,
) -> (ManifoldGuardianRpc, Keypair, FaId, SeatId) {
    rpc_with_owned_seat_and_origin(temp, guardian_verification_fee_account, None).await
}

async fn rpc_with_owned_seat_and_origin(
    temp: &TempDir,
    guardian_verification_fee_account: Option<Account>,
    push_gateway_origin: Option<PushGatewayOrigin>,
) -> (ManifoldGuardianRpc, Keypair, FaId, SeatId) {
    let rpc = rpc_with_config(temp, guardian_verification_fee_account, push_gateway_origin).await;
    let owner_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let owner_id = FaId(owner_key.x_only_public_key().0);
    let quote = rpc
        .get_quote(GetQuoteRequest {
            fa_id: owner_id,
            fedimintd_version: supported_fedimintd_version(),
            federation_size: FederationSize(7),
            plan: test_plan(),
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: None,
        })
        .await
        .unwrap();
    let created = rpc
        .create_seat(
            SignedRequest::create(
                &fedi_decentralized_service_manifold_guardian::CreateSeatRequest {
                    ts: now(),
                    fa_id: owner_id,
                    quote,
                    payment_signatures: Vec::new(),
                },
                &owner_key,
            )
            .unwrap(),
        )
        .await
        .unwrap()
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap()
        .into_inner();
    let CreateSeatOutcome::Accepted { seat_id, .. } = created.outcome else {
        panic!("free seat was refused")
    };
    (rpc, owner_key, owner_id, seat_id)
}

fn endpoint_setup(index: usize) -> fedimint_core::setup_code::PeerSetupCode {
    use fedimint_core::setup_code::{PeerEndpoints, PeerSetupCode};

    let index = u8::try_from(index).expect("test endpoint index fits u8");
    PeerSetupCode {
        name: format!("guardian-{index:02}"),
        endpoints: PeerEndpoints::Iroh {
            api_pk: iroh_base_035::SecretKey::from_bytes(&[0x60 + index; 32]).public(),
            p2p_pk: iroh_base_035::SecretKey::from_bytes(&[0x70 + index; 32]).public(),
        },
        federation_name: None,
        disable_base_fees: None,
        enabled_modules: None,
        federation_size: None,
        fedimint_version: fedimint_core::version::DkgVersion::parse("0.12.0").unwrap(),
        network: bitcoin::Network::Regtest,
    }
}

fn bare_dkg_code(setup: fedimint_core::setup_code::PeerSetupCode) -> GuardianCode {
    use fedimint_core::base32::{self, FEDIMINT_PREFIX};

    GuardianCode(base32::encode_prefixed(FEDIMINT_PREFIX, &setup))
}

async fn valid_dkg_codes(
    rpc: &ManifoldGuardianRpc,
    owner_key: &Keypair,
    owner_id: FaId,
    seat_id: &SeatId,
) -> Vec<GuardianCode> {
    rpc.fleet
        .config()
        .process_spawner
        .fake()
        .configure(seat_id, FakeApiState::default())
        .await;
    let own_code = rpc
        .get_dkg_code(
            SignedRequest::create(
                &GetDkgCodeRequest {
                    ts: now(),
                    fa_id: owner_id,
                    seat_id: seat_id.clone(),
                    federation_name: None,
                },
                owner_key,
            )
            .unwrap(),
        )
        .await
        .unwrap()
        .guardian_code;
    let mut codes = vec![own_code];
    codes.extend((1..7).map(|index| bare_dkg_code(endpoint_setup(index))));
    codes
}

#[tokio::test]
async fn start_dkg_ignores_callback_when_no_push_gateway_is_configured() {
    let temp = TempDir::new().unwrap();
    let (rpc, owner_key, owner_id, seat_id) = rpc_with_owned_seat(&temp, None).await;
    let guardian_codes = valid_dkg_codes(&rpc, &owner_key, owner_id, &seat_id).await;
    let callback = DkgCompletionCallback::new(DkgCompletionCallbackInput {
        callback_url: "https://push.example/hooks/id/secret".to_owned(),
        idempotency_key: "formation-dkg-complete".to_owned(),
    })
    .unwrap();

    rpc.start_dkg(
        SignedRequest::create(
            &StartDkgRequest {
                ts: now(),
                fa_id: owner_id,
                seat_id: seat_id.clone(),
                guardian_codes,
                completion_callback: Some(callback),
            },
            &owner_key,
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let row = sqlx::query_as::<_, (Option<String>, String)>(
        "SELECT completion_callback, completion_callback_status \
         FROM completion_callbacks WHERE quote_id = ?",
    )
    .bind(seat_id.as_bytes().as_slice())
    .fetch_one(&rpc.fleet.database_pool())
    .await
    .unwrap();
    assert_eq!(row, (None, "not_configured".to_owned()));
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn start_dkg_rejects_off_origin_callback_when_gateway_is_configured() {
    let temp = TempDir::new().unwrap();
    let origin =
        PushGatewayOrigin::parse("https://push.example/", PushGatewayOriginPolicy::HttpsOnly)
            .unwrap();
    let (rpc, owner_key, owner_id, seat_id) =
        rpc_with_owned_seat_and_origin(&temp, None, Some(origin)).await;
    let guardian_codes = valid_dkg_codes(&rpc, &owner_key, owner_id, &seat_id).await;
    let callback = DkgCompletionCallback::new(DkgCompletionCallbackInput {
        callback_url: "https://attacker.example/hooks/id/secret".to_owned(),
        idempotency_key: "formation-dkg-complete".to_owned(),
    })
    .unwrap();

    let error = rpc
        .start_dkg(
            SignedRequest::create(
                &StartDkgRequest {
                    ts: now(),
                    fa_id: owner_id,
                    seat_id,
                    guardian_codes,
                    completion_callback: Some(callback),
                },
                &owner_key,
            )
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ManifoldGuardianError::InvalidDkgInput(message)
            if message.starts_with("invalid DKG completion callback:"))
    );
    rpc.fleet.shutdown().await;
}

/// `GetVersion` names this build and an API version with the guardian
/// transfer whose `TransferSeat` carries the destination's admission proof
/// or, for a seat from a SeatGrant, none, whatever the policy says about
/// starting transfers.
#[tokio::test]
async fn get_version_names_this_release_and_its_api_version() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let version = rpc.get_version(GetVersionRequest).await.unwrap();
    assert_eq!(version.mg_version.to_string(), env!("CARGO_PKG_VERSION"));
    assert_eq!(
        version.api_version,
        fedi_decentralized_service_manifold_guardian::MgApiVersion(3)
    );
    assert!(
        version
            .supports(fedi_decentralized_service_manifold_guardian::CODE_SEAT_TRANSFER_API_VERSION)
    );
    assert!(
        version.supports(
            fedi_decentralized_service_manifold_guardian::GUARDIAN_TRANSFER_V2_API_VERSION
        )
    );
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn release_size_capabilities_are_advertised_and_enforced() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let availability = rpc
        .get_availability(GetAvailabilityRequest {})
        .await
        .unwrap();
    assert_eq!(
        availability.federation_sizes,
        FEDERATION_SIZES_0_1.map(FederationSize)
    );
    assert!(availability.federation_sizes.contains(&FederationSize(8)));
    assert!(availability.federation_sizes.contains(&FederationSize(20)));

    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    for size in FEDERATION_SIZES_0_1 {
        rpc.get_quote(GetQuoteRequest {
            fa_id: FaId(fa_key.x_only_public_key().0),
            fedimintd_version: supported_fedimintd_version(),
            federation_size: FederationSize(size),
            plan: test_plan(),
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: None,
        })
        .await
        .unwrap_or_else(|error| panic!("size {size} must be accepted: {error}"));
    }
    for size in [6, 21] {
        assert_eq!(
            rpc.get_quote(GetQuoteRequest {
                fa_id: FaId(fa_key.x_only_public_key().0),
                fedimintd_version: supported_fedimintd_version(),
                federation_size: FederationSize(size),
                plan: test_plan(),
                payment_federation_id: None,
                refund_issuance: None,
                seat_grant: None,
            })
            .await
            .unwrap_err(),
            ManifoldGuardianError::UnsupportedFederationSize
        );
    }
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn free_quote_creates_seat_and_replays_the_same_acceptance() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let quote = rpc
        .get_quote(GetQuoteRequest {
            fa_id,
            fedimintd_version: supported_fedimintd_version(),
            federation_size: FederationSize(7),
            plan: test_plan(),
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: None,
        })
        .await
        .unwrap();
    quote
        .clone()
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap();
    let request = fedi_decentralized_service_manifold_guardian::CreateSeatRequest {
        ts: now(),
        fa_id,
        quote,
        payment_signatures: Vec::new(),
    };
    let first = rpc
        .create_seat(SignedRequest::create(&request, &fa_key).unwrap())
        .await
        .unwrap();
    let replay = rpc
        .create_seat(SignedRequest::create(&request, &fa_key).unwrap())
        .await
        .unwrap();
    // A commitment is a function of the acceptance, not a stored blob: the
    // replay re-signs, so the payload is identical and the signature need not
    // be (ARCH-manifold-guardian-storage).
    assert_eq!(first.as_parts().0, replay.as_parts().0);
    replay
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap();
    let accepted = first
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap()
        .into_inner();
    let CreateSeatOutcome::Accepted {
        seat_id,
        guardian_fee_account,
    } = accepted.outcome
    else {
        panic!("free seat was refused")
    };
    assert_eq!(
        guardian_fee_account.as_account(),
        &rpc.fleet.guardian_fee_account_descriptor(&seat_id),
        "the signed acceptance commits the mnemonic-derived account for this exact seat"
    );
    assert_eq!(
        rpc.get_quote(GetQuoteRequest {
            fa_id,
            fedimintd_version: supported_fedimintd_version(),
            federation_size: FederationSize(7),
            plan: test_plan(),
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: None,
        })
        .await
        .unwrap_err(),
        ManifoldGuardianError::CapacityExhausted
    );
    rpc.fleet.shutdown().await;
}

/// A seat given away settles against nothing, so terms naming a payment
/// federation or refund outputs are not expressible for it: refuse rather than
/// quote something the requester did not ask for.
#[tokio::test]
async fn a_give_away_refuses_payment_material() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let request = GetQuoteRequest {
        fa_id: FaId(fa_key.x_only_public_key().0),
        fedimintd_version: supported_fedimintd_version(),
        federation_size: FederationSize(7),
        plan: test_plan(),
        payment_federation_id: Some(fedi_decentralized_service_manifold_guardian::FederationId(
            "some-federation".to_owned(),
        )),
        refund_issuance: None,
        seat_grant: None,
    };
    assert!(matches!(
        rpc.get_quote(request).await,
        Err(ManifoldGuardianError::PlanNotOffered)
    ));
}

#[tokio::test]
async fn a_priced_quote_refuses_a_federation_outside_the_accepted_set() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let price = Msats(1_024);
    rpc.fleet.set_offered_price(Some(price)).await.unwrap();
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let request = GetQuoteRequest {
        fa_id: FaId(fa_key.x_only_public_key().0),
        fedimintd_version: supported_fedimintd_version(),
        federation_size: FederationSize(7),
        plan: Plan::InfiniteBestEffort {
            price_msats: price.0,
        },
        payment_federation_id: Some(fedi_decentralized_service_manifold_guardian::FederationId(
            "not-in-the-common-set".to_owned(),
        )),
        refund_issuance: None,
        seat_grant: None,
    };
    // The accepted set is empty here, so any named federation is outside it —
    // as is naming none at all for a priced seat.
    assert!(matches!(
        rpc.get_quote(request.clone()).await,
        Err(ManifoldGuardianError::PaymentFederationNotAccepted)
    ));
    assert!(matches!(
        rpc.get_quote(GetQuoteRequest {
            payment_federation_id: None,
            ..request
        })
        .await,
        Err(ManifoldGuardianError::PaymentFederationNotAccepted)
    ));
}

#[tokio::test]
async fn quote_epoch_changes_only_when_quote_settings_change() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let request = GetQuoteRequest {
        fa_id,
        fedimintd_version: supported_fedimintd_version(),
        federation_size: FederationSize(7),
        plan: test_plan(),
        payment_federation_id: None,
        refund_issuance: None,
        seat_grant: None,
    };
    let quote = rpc.get_quote(request.clone()).await.unwrap();
    let epoch = quote
        .clone()
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap()
        .terms
        .offer_epoch;
    rpc.fleet.set_offered_price(Some(TEST_PRICE)).await.unwrap();
    assert_eq!(rpc.fleet.quote_offer().await.unwrap().epoch, epoch);

    rpc.fleet
        .set_offered_price(Some(Msats(1_000)))
        .await
        .unwrap();
    assert_ne!(rpc.fleet.quote_offer().await.unwrap().epoch, epoch);
    let response = rpc
        .create_seat(
            SignedRequest::create(
                &CreateSeatRequest {
                    ts: now(),
                    fa_id,
                    quote,
                    payment_signatures: Vec::new(),
                },
                &fa_key,
            )
            .unwrap(),
        )
        .await
        .unwrap()
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap();
    assert!(matches!(
        response.outcome,
        CreateSeatOutcome::Refused {
            reason: RefusalReason::OfferChanged,
            ..
        }
    ));
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn create_seat_rejects_quote_bound_to_another_fa() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let quoted_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let caller_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let quote = rpc
        .get_quote(GetQuoteRequest {
            fa_id: FaId(quoted_key.x_only_public_key().0),
            fedimintd_version: supported_fedimintd_version(),
            federation_size: FederationSize(7),
            plan: test_plan(),
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: None,
        })
        .await
        .unwrap();
    let request = fedi_decentralized_service_manifold_guardian::CreateSeatRequest {
        ts: now(),
        fa_id: FaId(caller_key.x_only_public_key().0),
        quote,
        payment_signatures: Vec::new(),
    };
    assert_eq!(
        rpc.create_seat(SignedRequest::create(&request, &caller_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::InvalidPayment
    );
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn create_seat_rejects_a_signed_incoherent_quote() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let quote = SignedResponse::create(
        &GetQuoteResponse {
            terms: QuoteTerms {
                quote_nonce: [1; 32],
                offer_epoch: OfferEpoch::from_bytes([0; 32]),
                request: GetQuoteRequest {
                    fa_id,
                    fedimintd_version: supported_fedimintd_version(),
                    federation_size: FederationSize(7),
                    plan: test_plan(),
                    payment_federation_id: None,
                    refund_issuance: None,
                    seat_grant: None,
                },
                // A manager signature authenticates these bytes but must not
                // make an incoherent price/payment pair redeemable.
                price_msats: 1,
                payment: None,
            },
        },
        &rpc.signing_key,
    )
    .unwrap();
    let request = CreateSeatRequest {
        ts: now(),
        fa_id,
        quote,
        payment_signatures: Vec::new(),
    };

    assert_eq!(
        rpc.create_seat(SignedRequest::create(&request, &fa_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::InvalidPayment
    );
    assert!(rpc.fleet.seat_summaries().await.unwrap().is_empty());
    rpc.fleet.shutdown().await;
}

/// A grant this MG issued, as an FA presents it.
async fn issued_grant(
    rpc: &ManifoldGuardianRpc,
    label: &str,
) -> SignedResponse<fedi_decentralized_service_manifold_guardian::SeatGrant> {
    let issued = rpc
        .fleet
        .create_seat_grant(Some(SeatGrantLabel::new(label).unwrap()))
        .await
        .unwrap();
    let crate::fleet::IssuedSeatGrantStatus::Unused { code } = issued.status else {
        panic!("a new grant is unused")
    };
    code.signed_grant().clone()
}

fn grant_quote_request(
    fa_id: FaId,
    federation_size: u16,
    grant: &SignedResponse<fedi_decentralized_service_manifold_guardian::SeatGrant>,
) -> GetQuoteRequest {
    GetQuoteRequest {
        fa_id,
        fedimintd_version: supported_fedimintd_version(),
        federation_size: FederationSize(federation_size),
        plan: Plan::InfiniteBestEffort { price_msats: 0 },
        payment_federation_id: None,
        refund_issuance: None,
        seat_grant: Some(grant.clone()),
    }
}

async fn create_seat_from(
    rpc: &ManifoldGuardianRpc,
    fa_key: &Keypair,
    quote: SignedResponse<GetQuoteResponse>,
) -> Result<CreateSeatOutcome, ManifoldGuardianError> {
    let request = CreateSeatRequest {
        ts: now(),
        fa_id: FaId(fa_key.x_only_public_key().0),
        quote,
        payment_signatures: Vec::new(),
    };
    Ok(rpc
        .create_seat(SignedRequest::create(&request, fa_key).unwrap())
        .await?
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap()
        .into_inner()
        .outcome)
}

fn grant_nonce(
    rpc: &ManifoldGuardianRpc,
    grant: &SignedResponse<fedi_decentralized_service_manifold_guardian::SeatGrant>,
) -> SeatGrantNonce {
    grant
        .clone()
        .verify(&rpc.signing_key.x_only_public_key().0)
        .unwrap()
        .into_inner()
        .grant_nonce
}

async fn grant_state(
    rpc: &ManifoldGuardianRpc,
    grant: &SignedResponse<fedi_decentralized_service_manifold_guardian::SeatGrant>,
) -> crate::fleet::IssuedSeatGrantStatus {
    let nonce = grant_nonce(rpc, grant);
    rpc.fleet
        .seat_grants()
        .await
        .unwrap()
        .into_iter()
        .find(|issued| issued.grant.grant_nonce == nonce)
        .expect("the grant is listed")
        .status
}

/// An FA that names a minimum Fedi fee this MG does not know is refused before
/// the seat's child is asked anything. This MG knows of no publication.
#[tokio::test]
async fn a_rate_naming_another_fedi_minimum_is_refused_before_child_access() {
    let temp = TempDir::new().unwrap();
    let (rpc, owner_key, owner_id, seat_id) = rpc_with_owned_seat(&temp, None).await;
    let set = async |key: &str, min_fedi_fee_ppm| {
        let request = SetMetaFieldRequest {
            ts: now(),
            fa_id: owner_id,
            seat_id: seat_id.clone(),
            expected_base: MetaConsensusBase::Absent,
            key: MetaFieldKey(key.to_owned()),
            value: MetaFieldValue("5000".to_owned()),
            min_fedi_fee_ppm,
        };
        rpc.set_meta_field(SignedRequest::create(&request, &owner_key).unwrap())
            .await
            .unwrap_err()
    };

    let status = GetStatusRequest {
        ts: now(),
        fa_id: owner_id,
        seat_id: seat_id.clone(),
    };
    let status = rpc
        .get_status(SignedRequest::create(&status, &owner_key).unwrap())
        .await
        .unwrap();
    assert_eq!(status.min_fedi_fee_ppm, Some(0));

    for key in [crate::guardian_fee::SEND_PPM_META_KEY, "federation_name"] {
        assert_eq!(
            set(key, Some(100)).await,
            ManifoldGuardianError::MetaValueInvalid
        );
        assert_ne!(
            set(key, None).await,
            ManifoldGuardianError::MetaValueInvalid
        );
    }
    rpc.fleet.shutdown().await;
}

/// SPEC-seat-grant: a grant quotes the free plan for 4..=20 guardians even
/// when this MG sells publicly at a price, outside its advertised sizes, with
/// no accepted payment federation and while its readiness gate is shut; the
/// quote writes nothing, the seat it creates records the grant as used, and
/// a replay of the same quote returns that seat.
#[tokio::test]
async fn a_seat_grant_redeems_a_free_seat_past_price_sizes_and_readiness() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    // Priced, with an empty accepted payment federation set: a public quote
    // cannot be paid at all.
    rpc.fleet
        .set_offered_price(Some(Msats(1_024)))
        .await
        .unwrap();
    rpc.fleet
        .set_seat_readiness(ReadinessReport {
            checked_at_ms: 2,
            relay: ReadinessOutcome::RelayDisconnected,
            discovery: ReadinessOutcome::Pass,
            bitcoin: ReadinessOutcome::BitcoinSyncing,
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
        })
        .await
        .unwrap();
    assert!(!rpc.fleet.ready_for_new_seats().await);
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let grant = issued_grant(&rpc, "Book club").await;

    // The public path is shut for this MG.
    assert_eq!(
        rpc.get_quote(GetQuoteRequest {
            seat_grant: None,
            plan: Plan::InfiniteBestEffort { price_msats: 1_024 },
            ..grant_quote_request(fa_id, 7, &grant)
        })
        .await
        .unwrap_err(),
        ManifoldGuardianError::CapacityExhausted
    );

    for size in [3, 21] {
        assert_eq!(
            rpc.get_quote(grant_quote_request(fa_id, size, &grant))
                .await
                .unwrap_err(),
            ManifoldGuardianError::UnsupportedFederationSize,
            "size {size}"
        );
    }
    // A grant is free: presenting it with the public price is not a plan it
    // quotes.
    assert_eq!(
        rpc.get_quote(GetQuoteRequest {
            plan: Plan::InfiniteBestEffort { price_msats: 1_024 },
            ..grant_quote_request(fa_id, 7, &grant)
        })
        .await
        .unwrap_err(),
        ManifoldGuardianError::PlanNotOffered
    );
    // 6 is outside the advertised sizes; 4 and 20 are the grant's bounds.
    assert!(!FEDERATION_SIZES_0_1.contains(&6));
    for size in [4, 6, 20] {
        let terms = rpc
            .get_quote(grant_quote_request(fa_id, size, &grant))
            .await
            .unwrap_or_else(|error| panic!("size {size} must be quoted: {error}"))
            .verify(&rpc.signing_key.x_only_public_key().0)
            .unwrap()
            .into_inner()
            .terms;
        assert_eq!(terms.price_msats, 0);
        assert_eq!(terms.payment, None);
    }
    // Quoting wrote nothing.
    assert!(matches!(
        grant_state(&rpc, &grant).await,
        crate::fleet::IssuedSeatGrantStatus::Unused { .. }
    ));
    assert!(rpc.fleet.seat_summaries().await.unwrap().is_empty());

    let quote = rpc
        .get_quote(grant_quote_request(fa_id, 4, &grant))
        .await
        .unwrap();
    let first = create_seat_from(&rpc, &fa_key, quote.clone())
        .await
        .unwrap();
    let CreateSeatOutcome::Accepted { seat_id, .. } = &first else {
        panic!("a grant quote is refused: {first:?}")
    };
    assert_eq!(
        create_seat_from(&rpc, &fa_key, quote).await.unwrap(),
        first,
        "replaying the quote returns the seat it created"
    );
    assert_eq!(
        grant_state(&rpc, &grant).await,
        crate::fleet::IssuedSeatGrantStatus::Used {
            seat_id: seat_id.clone()
        }
    );
    let summaries = rpc.fleet.seat_summaries().await.unwrap();
    assert_eq!(summaries.len(), 1);
    let redemption = summaries[0].seat_grant.as_ref().expect("grant recorded");
    assert_eq!(
        redemption.label.as_ref().map(SeatGrantLabel::as_str),
        Some("Book club")
    );
    // The one slot is taken, but a used grant is refused as used first.
    assert_eq!(
        rpc.get_quote(grant_quote_request(fa_id, 4, &grant))
            .await
            .unwrap_err(),
        ManifoldGuardianError::SeatGrantUnusable
    );
    rpc.fleet.shutdown().await;
}

/// SPEC-guardian-transfer: a guardian can move onto a seat that the FA took
/// with a guardian code. The free grant seat takes the pull like a bought
/// one and keeps its grant, so the moved guardian is a code seat here too,
/// and the code it came from stays used.
#[tokio::test]
async fn a_seat_from_a_seat_grant_takes_a_transferred_guardian() {
    use fedi_decentralized_service_manifold_guardian::PullSeatRequest;
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let grant = issued_grant(&rpc, "Replacement").await;
    let quote = rpc
        .get_quote(grant_quote_request(fa_id, 4, &grant))
        .await
        .unwrap();
    let CreateSeatOutcome::Accepted { seat_id, .. } =
        create_seat_from(&rpc, &fa_key, quote).await.unwrap()
    else {
        panic!("a grant quote is refused")
    };
    let transfer = SeatTransferGrant {
        ts: now(),
        fa_id,
        federation_id: fedi_decentralized_service_manifold_guardian::FederationId("test".into()),
        source: fedi_decentralized_service_manifold_guardian::Locator::new(
            fedi_iroh_rpc::iroh::EndpointAddr::new(
                fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[72; 32]).public(),
            ),
            Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng())
                .x_only_public_key()
                .0,
        ),
        source_seat_id: SeatId::from(fedi_decentralized_service_manifold_guardian::QuoteId(
            [73; 32],
        )),
        destination_service_pubkey: rpc.fleet.identity().derive_service_pubkey(),
        destination_seat_id: seat_id.clone(),
    };
    let pull = PullSeatRequest {
        ts: now(),
        fa_id,
        seat_id: seat_id.clone(),
        grant: SignedRequest::create(&transfer, &fa_key).unwrap(),
        completion_callback: None,
    };
    rpc.pull_seat(SignedRequest::create(&pull, &fa_key).unwrap())
        .await
        .unwrap();
    assert!(
        rpc.fleet
            .db()
            .incoming_transfer(&seat_id)
            .await
            .unwrap()
            .is_some(),
        "the grant seat stores the move"
    );
    assert_eq!(
        rpc.fleet
            .db()
            .list_seats()
            .await
            .unwrap()
            .into_iter()
            .find(|seat| seat.facts.seat_id == seat_id)
            .and_then(|seat| seat.facts.seat_grant)
            .map(|redemption| redemption.grant_nonce),
        Some(grant_nonce(&rpc, &grant)),
        "the seat still came from the code"
    );
    assert_eq!(
        grant_state(&rpc, &grant).await,
        crate::fleet::IssuedSeatGrantStatus::Used { seat_id }
    );
    rpc.fleet.shutdown().await;
}

/// The leader's setup code fixes a new federation's modules. A seat redeemed
/// from a SeatGrant belongs to a code-based federation and leads with Fedi's
/// `fedi-social` module on top of the Manifold set; a seat taken through the
/// public offer leads with the Manifold set alone, and a code without a
/// federation name names no modules (SPEC-seat-grant *Modules*).
#[tokio::test]
async fn a_grant_seat_leads_dkg_with_fedi_social_and_a_sold_seat_does_not() {
    use fedimint_core::base32::{self, FEDIMINT_PREFIX};
    use fedimint_core::setup_code::PeerSetupCode;

    async fn code(
        rpc: &ManifoldGuardianRpc,
        key: &Keypair,
        seat_id: &SeatId,
        federation_name: Option<&str>,
    ) -> (GuardianCode, Option<std::collections::BTreeSet<String>>) {
        let code = rpc
            .get_dkg_code(
                SignedRequest::create(
                    &GetDkgCodeRequest {
                        ts: now(),
                        fa_id: FaId(key.x_only_public_key().0),
                        seat_id: seat_id.clone(),
                        federation_name: federation_name
                            .map(|name| FederationName(name.to_owned())),
                    },
                    key,
                )
                .unwrap(),
            )
            .await
            .unwrap()
            .guardian_code;
        let setup: PeerSetupCode = base32::decode_prefixed(FEDIMINT_PREFIX, &code.0).unwrap();
        let modules = setup
            .enabled_modules
            .map(|kinds| kinds.iter().map(ToString::to_string).collect());
        (code, modules)
    }
    let manifold = [
        "lnv2",
        "meta",
        "mintv2",
        "multi_sig_stability_pool",
        "walletv2",
    ];
    let expected = |extra: &[&str]| {
        Some(
            manifold
                .iter()
                .chain(extra)
                .map(|kind| (*kind).to_owned())
                .collect::<std::collections::BTreeSet<_>>(),
        )
    };

    let sold_temp = TempDir::new().unwrap();
    let (sold, sold_key, _, sold_seat) = rpc_with_owned_seat(&sold_temp, None).await;
    assert_eq!(
        code(&sold, &sold_key, &sold_seat, Some("Sold")).await.1,
        expected(&[])
    );
    sold.fleet.shutdown().await;

    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let grant = issued_grant(&rpc, "Book club").await;
    let quote = rpc
        .get_quote(grant_quote_request(
            FaId(fa_key.x_only_public_key().0),
            4,
            &grant,
        ))
        .await
        .unwrap();
    let CreateSeatOutcome::Accepted { seat_id, .. } =
        create_seat_from(&rpc, &fa_key, quote).await.unwrap()
    else {
        panic!("a grant quote is refused")
    };
    rpc.fleet
        .config()
        .process_spawner
        .fake()
        .configure(&seat_id, FakeApiState::default())
        .await;
    assert_eq!(code(&rpc, &fa_key, &seat_id, None).await.1, None);
    let (leader, modules) = code(&rpc, &fa_key, &seat_id, Some("Book club")).await;
    assert_eq!(modules, expected(&["fedi-social"]));

    // StartDkg recomputes the seat's own code before it starts, so the code
    // the FA was handed is the one the ceremony runs with.
    let mut guardian_codes = vec![leader];
    guardian_codes.extend((1..4).map(|index| bare_dkg_code(endpoint_setup(index))));
    rpc.start_dkg(
        SignedRequest::create(
            &StartDkgRequest {
                ts: now(),
                fa_id: FaId(fa_key.x_only_public_key().0),
                seat_id: seat_id.clone(),
                guardian_codes,
                completion_callback: None,
            },
            &fa_key,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    rpc.fleet.shutdown().await;
}

/// A used grant and a revoked grant are refused with the same error at both
/// GetQuote and CreateSeat, so an FA cannot tell which happened.
#[tokio::test]
async fn used_and_revoked_grants_are_refused_alike() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    rpc.fleet.set_max_seats(Some(3)).await.unwrap();
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let other_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);

    // Two quotes for one grant from two FAs: the first seat uses it.
    let used = issued_grant(&rpc, "used").await;
    let first_quote = rpc
        .get_quote(grant_quote_request(fa_id, 5, &used))
        .await
        .unwrap();
    let second_quote = rpc
        .get_quote(grant_quote_request(
            FaId(other_key.x_only_public_key().0),
            5,
            &used,
        ))
        .await
        .unwrap();
    assert!(matches!(
        create_seat_from(&rpc, &fa_key, first_quote).await.unwrap(),
        CreateSeatOutcome::Accepted { .. }
    ));
    let used_at_create = create_seat_from(&rpc, &other_key, second_quote)
        .await
        .unwrap_err();
    let used_at_quote = rpc
        .get_quote(grant_quote_request(fa_id, 5, &used))
        .await
        .unwrap_err();

    // A grant quoted, then revoked before its seat is created.
    let revoked = issued_grant(&rpc, "revoked").await;
    let revoked_quote = rpc
        .get_quote(grant_quote_request(fa_id, 5, &revoked))
        .await
        .unwrap();
    let revoked_nonce = grant_nonce(&rpc, &revoked);
    rpc.fleet.revoke_seat_grant(&revoked_nonce).await.unwrap();
    // Repeating a revocation succeeds; a used grant has nothing to revoke.
    rpc.fleet.revoke_seat_grant(&revoked_nonce).await.unwrap();
    rpc.fleet
        .revoke_seat_grant(&grant_nonce(&rpc, &used))
        .await
        .unwrap_err();
    let revoked_at_create = create_seat_from(&rpc, &fa_key, revoked_quote)
        .await
        .unwrap_err();
    let revoked_at_quote = rpc
        .get_quote(grant_quote_request(fa_id, 5, &revoked))
        .await
        .unwrap_err();

    for error in [
        used_at_create,
        used_at_quote,
        revoked_at_create,
        revoked_at_quote,
    ] {
        assert_eq!(error, ManifoldGuardianError::SeatGrantUnusable);
    }
    assert_eq!(rpc.fleet.seat_summaries().await.unwrap().len(), 1);
    assert_eq!(
        grant_state(&rpc, &revoked).await,
        crate::fleet::IssuedSeatGrantStatus::Revoked
    );
    rpc.fleet.shutdown().await;
}

/// A grant skips readiness but not capacity, and its quote is bound to the
/// offer epoch like any other: a stale one is refused without using the
/// grant.
#[tokio::test]
async fn a_seat_grant_still_needs_capacity_and_a_current_epoch() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let grant = issued_grant(&rpc, "late").await;

    let stale = rpc
        .get_quote(grant_quote_request(fa_id, 9, &grant))
        .await
        .unwrap();
    rpc.fleet.set_offered_price(Some(Msats(7))).await.unwrap();
    assert!(matches!(
        create_seat_from(&rpc, &fa_key, stale).await.unwrap(),
        CreateSeatOutcome::Refused {
            reason: RefusalReason::OfferChanged,
            ..
        }
    ));
    assert!(matches!(
        grant_state(&rpc, &grant).await,
        crate::fleet::IssuedSeatGrantStatus::Unused { .. }
    ));

    rpc.fleet.set_max_seats(Some(0)).await.unwrap();
    assert_eq!(
        rpc.get_quote(grant_quote_request(fa_id, 9, &grant))
            .await
            .unwrap_err(),
        ManifoldGuardianError::CapacityExhausted
    );
    rpc.fleet.shutdown().await;
}

/// A grant this MG's key signed for another install (before a restore, or
/// on another host sharing the mnemonic) is refused like a used or revoked
/// one, at GetQuote and at CreateSeat.
#[tokio::test]
async fn a_grant_from_another_install_is_unusable() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let other_install = SignedResponse::create(
        &fedi_decentralized_service_manifold_guardian::SeatGrant {
            grant_nonce: SeatGrantNonce::from_bytes([9; 32]),
            installation:
                fedi_decentralized_service_manifold_guardian::SeatGrantInstallation::from_bytes(
                    [0xee; 32],
                ),
            issued_at: fedi_decentralized_service_manifold_guardian::Timestamp(1),
            label: None,
        },
        &rpc.signing_key,
    )
    .unwrap();
    assert_eq!(
        rpc.get_quote(grant_quote_request(fa_id, 8, &other_install))
            .await
            .unwrap_err(),
        ManifoldGuardianError::SeatGrantUnusable
    );

    let offer = rpc.fleet.quote_offer().await.unwrap();
    let quote = SignedResponse::create(
        &GetQuoteResponse {
            terms: QuoteTerms {
                quote_nonce: [3; 32],
                offer_epoch: offer.epoch,
                request: grant_quote_request(fa_id, 8, &other_install),
                price_msats: 0,
                payment: None,
            },
        },
        &rpc.signing_key,
    )
    .unwrap();
    assert_eq!(
        create_seat_from(&rpc, &fa_key, quote).await.unwrap_err(),
        ManifoldGuardianError::SeatGrantUnusable
    );
    assert!(rpc.fleet.seat_summaries().await.unwrap().is_empty());
    rpc.fleet.shutdown().await;
}

/// Only this MG's own signature makes a grant: one signed by another key is
/// refused at GetQuote, and at CreateSeat even inside a quote this MG signed.
#[tokio::test]
async fn a_grant_signed_by_another_key_is_refused() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    let fa_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let foreign = SignedResponse::create(
        &fedi_decentralized_service_manifold_guardian::SeatGrant {
            grant_nonce: SeatGrantNonce::from_bytes([9; 32]),
            installation: rpc.fleet.seat_grant_installation().await.unwrap(),
            issued_at: fedi_decentralized_service_manifold_guardian::Timestamp(1),
            label: None,
        },
        &Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng()),
    )
    .unwrap();
    assert_eq!(
        rpc.get_quote(grant_quote_request(fa_id, 8, &foreign))
            .await
            .unwrap_err(),
        ManifoldGuardianError::Unauthorized
    );

    let offer = rpc.fleet.quote_offer().await.unwrap();
    let quote = SignedResponse::create(
        &GetQuoteResponse {
            terms: QuoteTerms {
                quote_nonce: [2; 32],
                offer_epoch: offer.epoch,
                request: grant_quote_request(fa_id, 8, &foreign),
                price_msats: 0,
                payment: None,
            },
        },
        &rpc.signing_key,
    )
    .unwrap();
    assert_eq!(
        create_seat_from(&rpc, &fa_key, quote).await.unwrap_err(),
        ManifoldGuardianError::InvalidPayment
    );
    assert!(rpc.fleet.seat_summaries().await.unwrap().is_empty());
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn wrong_owner_precedes_policy_and_unsupported_results() {
    let temp = TempDir::new().unwrap();
    let (rpc, victim_key, victim_id, seat_id) = rpc_with_owned_seat(&temp, None).await;

    let attacker_key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let attacker_id = FaId(attacker_key.x_only_public_key().0);

    let remove = RemoveSeatRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
    };
    assert_eq!(
        rpc.remove_seat(SignedRequest::create(&remove, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat,
    );
    let transfer = SeatTransferGrant {
        ts: now(),
        fa_id: attacker_id,
        federation_id: fedi_decentralized_service_manifold_guardian::FederationId("test".into()),
        source: fedi_decentralized_service_manifold_guardian::Locator::new(
            fedi_iroh_rpc::iroh::EndpointAddr::new(
                fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[71; 32]).public(),
            ),
            rpc.fleet.identity().derive_service_pubkey(),
        ),
        source_seat_id: seat_id.clone(),
        destination_service_pubkey: attacker_key.x_only_public_key().0,
        destination_seat_id: seat_id.clone(),
    };
    let pull = TransferSeatRequest {
        ts: now(),
        destination_service_pubkey: attacker_key.x_only_public_key().0,
        grant: SignedRequest::create(&transfer, &attacker_key).unwrap(),
    };
    assert_eq!(
        rpc.transfer_seat(crate::test_support::transfer_call(&pull, &attacker_key))
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat,
    );

    let get_code = GetDkgCodeRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        federation_name: Some(FederationName("victim federation".to_owned())),
    };
    assert_eq!(
        rpc.get_dkg_code(SignedRequest::create(&get_code, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let restart = RestartDkgRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        guardian_codes: Vec::new(),
    };
    assert_eq!(
        rpc.restart_dkg(SignedRequest::create(&restart, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let start = StartDkgRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        guardian_codes: Vec::new(),
        completion_callback: None,
    };
    assert_eq!(
        rpc.start_dkg(SignedRequest::create(&start, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let status = GetStatusRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
    };
    assert_eq!(
        rpc.get_status(SignedRequest::create(&status, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let invite = GetInviteCodeRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
    };
    assert_eq!(
        rpc.get_invite_code(SignedRequest::create(&invite, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    // Once ownership succeeds, malformed human-facing names remain typed
    // policy errors and are rejected before the unavailable child is touched.
    let invalid_name = GetDkgCodeRequest {
        ts: now(),
        fa_id: victim_id,
        seat_id: seat_id.clone(),
        federation_name: Some(FederationName("federation\nname".to_owned())),
    };
    assert!(matches!(
        rpc.get_dkg_code(SignedRequest::create(&invalid_name, &victim_key).unwrap())
            .await,
        Err(ManifoldGuardianError::InvalidDkgInput(_))
    ));

    let peer_attestation = GetPeerAttestationRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
    };
    assert_eq!(
        rpc.get_peer_attestation(SignedRequest::create(&peer_attestation, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let set_meta = SetMetaFieldRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        expected_base: MetaConsensusBase::Absent,
        key: MetaFieldKey("fedi:test".to_owned()),
        value: MetaFieldValue("value".to_owned()),
        min_fedi_fee_ppm: None,
    };
    assert_eq!(
        rpc.set_meta_field(SignedRequest::create(&set_meta, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let formation_meta = ProposeFormationMetaRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        expected_base: MetaConsensusBase::Absent,
        seat_bindings: vec![],
        fa_fee_account: GuardianFeeAccount::try_from(
            rpc.fleet.guardian_fee_account_descriptor(&seat_id),
        )
        .unwrap(),
        guardian_verification_fee_account: GuardianFeeAccount::try_from(
            rpc.fleet.guardian_fee_account_descriptor(&seat_id),
        )
        .unwrap(),
        send_ppm: 5_000,
    };
    assert_eq!(
        rpc.propose_formation_meta(SignedRequest::create(&formation_meta, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let register_gateway = RegisterGatewayRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
        gateway_api: GatewayApiUrl::try_from("https://gateway.example/").unwrap(),
    };
    assert_eq!(
        rpc.register_gateway(SignedRequest::create(&register_gateway, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );

    let owner_account = rpc.fleet.guardian_fee_account_descriptor(&seat_id);
    let production_formation_request = ProposeFormationMetaRequest {
        ts: now(),
        fa_id: victim_id,
        seat_id: seat_id.clone(),
        expected_base: MetaConsensusBase::Absent,
        seat_bindings: vec![],
        fa_fee_account: GuardianFeeAccount::try_from(owner_account.clone()).unwrap(),
        guardian_verification_fee_account: GuardianFeeAccount::try_from(owner_account).unwrap(),
        send_ppm: 5_000,
    };
    assert_eq!(
        rpc.propose_formation_meta(
            SignedRequest::create(&production_formation_request, &victim_key).unwrap(),
        )
        .await
        .unwrap_err(),
        ManifoldGuardianError::GuardianVerificationFeeAccountUnavailable,
        "an unconfigured Guardian Verification Fee account fails closed before child access",
    );

    let configured_account = Account::single(
        bitcoin::secp256k1::PublicKey::from_secret_key(
            bitcoin::secp256k1::SECP256K1,
            &bitcoin::secp256k1::SecretKey::from_slice(&[29; 32]).unwrap(),
        ),
        stability_pool_client::common::AccountType::BtcDepositor,
    );
    let configured_temp = TempDir::new().unwrap();
    let (configured_rpc, configured_owner_key, configured_owner_id, configured_seat_id) =
        rpc_with_owned_seat(&configured_temp, Some(configured_account)).await;
    let configured_owner_account = configured_rpc
        .fleet
        .guardian_fee_account_descriptor(&configured_seat_id);
    let mismatched_formation_request = ProposeFormationMetaRequest {
        ts: now(),
        fa_id: configured_owner_id,
        seat_id: configured_seat_id,
        expected_base: MetaConsensusBase::Absent,
        seat_bindings: vec![],
        fa_fee_account: GuardianFeeAccount::try_from(configured_owner_account.clone()).unwrap(),
        guardian_verification_fee_account: GuardianFeeAccount::try_from(configured_owner_account)
            .unwrap(),
        send_ppm: 5_000,
    };
    assert_eq!(
        configured_rpc
            .propose_formation_meta(
                SignedRequest::create(&mismatched_formation_request, &configured_owner_key)
                    .unwrap(),
            )
            .await
            .unwrap_err(),
        ManifoldGuardianError::GuardianVerificationFeeAccountMismatch,
        "a mismatched stated account fails before the seat child or vote path",
    );

    let stats = GetFedimintStatsRequest {
        ts: now(),
        fa_id: attacker_id,
        seat_id: seat_id.clone(),
    };
    assert_eq!(
        rpc.get_fedimint_stats(SignedRequest::create(&stats, &attacker_key).unwrap())
            .await
            .unwrap_err(),
        ManifoldGuardianError::UnknownSeat
    );
    // The owner reaches the seat, which has no federation to report on yet.
    let owner_stats = GetFedimintStatsRequest {
        ts: now(),
        fa_id: victim_id,
        seat_id,
    };
    assert!(matches!(
        rpc.get_fedimint_stats(SignedRequest::create(&owner_stats, &victim_key).unwrap())
            .await,
        Err(ManifoldGuardianError::WrongState { .. })
    ));
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn transfer_source_and_removal_validate_requests_on_bitcoin() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc_with_network(&temp, None, None, bitcoin::Network::Bitcoin).await;
    let key = Keypair::new(secp256k1::SECP256K1, &mut rand::thread_rng());
    let fa_id = FaId(key.x_only_public_key().0);
    let seat_id = SeatId::from(fedi_decentralized_service_manifold_guardian::QuoteId(
        [72; 32],
    ));
    let remove = RemoveSeatRequest {
        ts: Timestamp(0),
        fa_id,
        seat_id: seat_id.clone(),
    };
    assert!(matches!(
        rpc.remove_seat(SignedRequest::create(&remove, &key).unwrap())
            .await,
        Err(ManifoldGuardianError::Unauthorized),
    ));
    let transfer = SeatTransferGrant {
        ts: Timestamp(0),
        fa_id,
        federation_id: fedi_decentralized_service_manifold_guardian::FederationId("test".into()),
        source: fedi_decentralized_service_manifold_guardian::Locator::new(
            fedi_iroh_rpc::iroh::EndpointAddr::new(
                fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[73; 32]).public(),
            ),
            rpc.fleet.identity().derive_service_pubkey(),
        ),
        source_seat_id: seat_id.clone(),
        destination_service_pubkey: key.x_only_public_key().0,
        destination_seat_id: seat_id,
    };
    let pull = TransferSeatRequest {
        ts: Timestamp(0),
        destination_service_pubkey: key.x_only_public_key().0,
        grant: SignedRequest::create(&transfer, &key).unwrap(),
    };
    assert!(matches!(
        rpc.transfer_seat(crate::test_support::transfer_call(&pull, &key))
            .await,
        Err(ManifoldGuardianError::Unauthorized),
    ));
    rpc.fleet.shutdown().await;
}

/// A trust-material source with no relay behind it.
struct FakeTrustMaterialSource {
    authorizations: Vec<fedi_decentralized_domain::HolderAuthorizationEnvelope>,
}

impl crate::service::TrustMaterialSource for FakeTrustMaterialSource {
    fn iroh_endpoint_url(&self) -> fedi_decentralized_domain::Url {
        fedi_decentralized_domain::Url("iroh://test-endpoint".to_owned())
    }

    fn holder_authorizations(&self) -> Vec<fedi_decentralized_domain::HolderAuthorizationEnvelope> {
        self.authorizations.clone()
    }
}

fn trust_material_request()
-> fedi_decentralized_service_manifold_guardian::GetMgTrustMaterialRequest {
    fedi_decentralized_service_manifold_guardian::GetMgTrustMaterialRequest {
        version: fedi_decentralized_domain::ProtocolV1,
    }
}

#[tokio::test]
async fn trust_material_is_unsupported_until_a_source_is_bound() {
    // Before the runtime source is bound, MG has no complete holder
    // authorization input. Answering with an empty document would let a verifier
    // read "not participating" as "participating but untrusted".
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;

    let error = rpc
        .get_fman_trust_material(trust_material_request())
        .await
        .unwrap_err();

    assert!(
        matches!(error, ManifoldGuardianError::UnsupportedVerb { .. }),
        "expected UnsupportedVerb, got {error:?}"
    );
    rpc.fleet.shutdown().await;
}

#[tokio::test]
async fn trust_material_is_signed_for_the_mg_identity() {
    let temp = TempDir::new().unwrap();
    let rpc = rpc(&temp).await;
    rpc.bind_trust_material_source(Arc::new(FakeTrustMaterialSource {
        authorizations: vec![],
    }));

    let response = rpc
        .get_fman_trust_material(trust_material_request())
        .await
        .unwrap();
    let expected = fedi_decentralized_domain::Pubkey(rpc.attestation_keys.public_key().to_string());
    let now = fedi_decentralized_domain::Timestamp(response.material.issued_at.0);
    response
        .verify_for_mg(&expected, now, 3600)
        .expect("the MG's own response verifies for its consensus-listed identity");

    rpc.fleet.shutdown().await;
}
