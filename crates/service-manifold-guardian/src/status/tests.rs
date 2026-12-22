use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
use sha2::{Digest as _, Sha256};
use stability_pool_common::{Account, AccountType};

use super::*;

fn formation_binding() -> FormationSeatBinding {
    use fedi_decentralized_services::domain::{
        FederationId, GuardianIdentity, HashBytes, MgPeerAttestationStatement, PeerId, ProtocolV1,
        Pubkey, SchnorrSignatureProof,
    };
    use nostr::secp256k1::Message;

    let keys = nostr::Keys::generate();
    let attestation = MgPeerAttestationStatement {
        mg_pubkey: Pubkey(keys.public_key().to_string()),
        federation_id: FederationId("federation".to_owned()),
        federation_config_hash: HashBytes(vec![1; 32]),
        peer_id: PeerId("0".to_owned()),
        guardian_identity: GuardianIdentity("guardian".to_owned()),
        guardian_fee_account: raw_account(1),
        issued_at: Timestamp(1_700_000_000),
    };
    let signature = keys.sign_schnorr(&Message::from_digest(attestation.digest().unwrap()));
    FormationSeatBinding {
        endpoint_proof: SeatEndpointProof {
            signature: vec![0; 64],
        },
        attestation: MgPeerAttestation {
            version: ProtocolV1,
            attestation,
            proof: SchnorrSignatureProof { signature },
        },
    }
}

fn raw_account(byte: u8) -> Account {
    Account::single(
        PublicKey::from_secret_key(
            &Secp256k1::new(),
            &SecretKey::from_slice(&[byte; 32]).expect("fixed test scalar is valid"),
        ),
        AccountType::BtcDepositor,
    )
}

fn account(byte: u8) -> GuardianFeeAccount {
    raw_account(byte).try_into().unwrap()
}

fn manifold_4_1_1(guardian_count: u8) -> Vec<GuardianFeeRecipient> {
    let mut recipients = (1..=guardian_count)
        .map(|byte| GuardianFeeRecipient::new(account(byte), GUARDIAN_GUARDIAN_FEE_WEIGHT))
        .chain([
            GuardianFeeRecipient::new(account(30), FA_GUARDIAN_FEE_WEIGHT),
            GuardianFeeRecipient::new(account(31), GUARDIAN_VERIFICATION_FEE_WEIGHT),
        ])
        .collect::<Vec<_>>();
    recipients.sort_by_key(|recipient| recipient.account.as_account().id());
    recipients
}

#[test]
fn canonical_weighted_recipient_vectors_are_stable() {
    let expected = [
        (
            7,
            "c87c676ba26dd04a2d5d2bc71909529643d19f01c9c8a20b450dd2d3a35e48de",
        ),
        (
            10,
            "545d596eb3d422ed4b843c32047ee5268047dc79a73a703a17aae98e48450cea",
        ),
        (
            13,
            "322b1d6998e4d4d376cc0eb60966adf09c31eb76ad987fee68878710a2ab7860",
        ),
        (
            20,
            "fd9581a6447c03401dfff3f91644d8cec6c72abc59051b2b3ee4933437452a00",
        ),
    ];
    let actual = expected
        .iter()
        .map(|(guardian_count, _)| {
            let recipients = manifold_4_1_1(*guardian_count);
            let value = canonical_guardian_fee_recipient_list(&recipients).unwrap();
            assert_eq!(
                recipients.iter().map(|entry| entry.weight).sum::<u64>(),
                u64::from(*guardian_count)
                    + FA_GUARDIAN_FEE_WEIGHT
                    + GUARDIAN_VERIFICATION_FEE_WEIGHT,
            );
            (
                *guardian_count,
                hex::encode(Sha256::digest(value.as_bytes())),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        expected
            .into_iter()
            .map(|(count, digest)| (count, digest.to_owned()))
            .collect::<Vec<_>>(),
    );
}

#[test]
fn weighted_recipient_entries_contain_only_the_account_and_weight() {
    let value = canonical_guardian_fee_recipient_list(&manifold_4_1_1(1)).unwrap();
    let value: serde_json::Value = serde_json::from_str(&value).unwrap();
    let entry = &value["recipients"][0];

    assert_eq!(
        entry.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["account", "weight"]
    );
}

#[test]
fn formation_meta_response_is_only_a_vote_acknowledgement() {
    assert_eq!(
        serde_json::to_value(ProposeFormationMetaResponse).unwrap(),
        serde_json::Value::Null,
    );
}

#[test]
fn formation_meta_request_rejects_too_many_bindings_during_deserialization() {
    let secret = secp256k1::SecretKey::from_slice(&[2; 32]).unwrap();
    let fa_id = FaId(
        secp256k1::PublicKey::from_secret_key(&secp256k1::SECP256K1, &secret)
            .x_only_public_key()
            .0,
    );
    let request = ProposeFormationMetaRequest {
        ts: Timestamp(1_700_000_000),
        fa_id,
        seat_id: SeatId::from(crate::QuoteId([3; 32])),
        expected_base: MetaConsensusBase::Absent,
        seat_bindings: vec![formation_binding(); MG_SEAT_BINDINGS_MAX_COUNT],
        fa_fee_account: account(2),
        guardian_verification_fee_account: account(3),
        send_ppm: 5_000,
        expected_min_fedi_fee_ppm: None,
    };
    let mut value = serde_json::to_value(request).unwrap();
    assert!(
        serde_json::from_value::<ProposeFormationMetaRequest>(value.clone()).is_ok(),
        "the exact count limit must remain admissible"
    );
    value["seat_bindings"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::to_value(formation_binding()).unwrap());
    let error = serde_json::from_value::<ProposeFormationMetaRequest>(value).unwrap_err();
    assert!(
        error.to_string().contains("exceed maximum count"),
        "{error}"
    );
}

#[test]
fn semantic_account_rejects_wrong_type_and_multisig() {
    let key = *raw_account(1).as_single().unwrap();
    assert_eq!(
        GuardianFeeAccount::try_from(Account::single(key, AccountType::Provider)),
        Err(GuardianFeeAccountError),
    );

    let multisig: Result<GuardianFeeAccount, _> = serde_json::from_value(serde_json::json!({
        "acc_type": "BtcDepositor",
        "pub_keys": [raw_account(1).as_single().unwrap(), raw_account(2).as_single().unwrap()],
        "threshold": 2,
    }));
    assert!(multisig.is_err());
}

#[test]
fn weight_and_canonical_order_are_enforced() {
    let mut recipients = manifold_4_1_1(7);
    recipients.swap(0, 1);
    assert_eq!(
        canonical_guardian_fee_recipient_list(&recipients),
        Err(GuardianFeeRecipientListError::NotCanonical),
    );

    let mut recipients = manifold_4_1_1(7);
    recipients[0].weight = 0;
    assert_eq!(
        canonical_guardian_fee_recipient_list(&recipients),
        Err(GuardianFeeRecipientListError::InvalidWeight),
    );
}

#[test]
fn duplicate_full_accounts_are_refused_as_non_canonical() {
    let mut recipients = manifold_4_1_1(7);
    let fa_index = recipients
        .iter()
        .position(|recipient| recipient.weight == FA_GUARDIAN_FEE_WEIGHT)
        .unwrap();
    let guardian_index = recipients
        .iter()
        .position(|recipient| recipient.weight == GUARDIAN_GUARDIAN_FEE_WEIGHT)
        .unwrap();
    recipients[fa_index] = GuardianFeeRecipient::new(
        recipients[guardian_index].account.clone(),
        FA_GUARDIAN_FEE_WEIGHT,
    );
    recipients.sort_by_key(|recipient| recipient.account.as_account().id());
    assert_eq!(
        canonical_guardian_fee_recipient_list(&recipients),
        Err(GuardianFeeRecipientListError::NotCanonical),
    );
}

#[test]
fn dkg_status_has_only_peer_connections() {
    let info: DkgStatusInfo = serde_json::from_value(serde_json::json!({
        "peer_connections": [],
    }))
    .unwrap();

    assert_eq!(
        serde_json::to_value(info).unwrap(),
        serde_json::json!({ "peer_connections": [] }),
    );
}

#[test]
fn fedi_min_fee_accepts_only_its_canonical_encoding() {
    let minimum = FediMinFee::new(raw_account(31).id(), 100);
    let value = minimum.canonical_string().unwrap();
    assert_eq!(
        value,
        format!(
            r#"{{"account_id":"{}","min_ppm":100,"version":1}}"#,
            raw_account(31).id()
        )
    );
    assert_eq!(FediMinFee::parse_canonical(&value), Ok(minimum));

    for refused in [
        value.replace("\"version\":1", "\"version\":2"),
        value.replace("100", "0"),
        value.replace(',', ", "),
        value.replace('}', ",\"extra\":1}"),
        " ".repeat(MAX_FEDI_MIN_FEE_BYTES + 1),
        String::new(),
    ] {
        assert_eq!(FediMinFee::parse_canonical(&refused), Err(FediMinFeeError));
    }
}

/// Fedi's weighted share equals 100 ppm at 100 * (guardians + 5) ppm.
#[test]
fn a_rate_needs_fedis_minimum_only_below_the_crossover() {
    let fedi = raw_account(31);
    let minimum = Some(FediMinFee::new(fedi.id(), 100));
    for (guardians, crossover) in [(4_u8, 900), (10, 1_500), (13, 1_800), (20, 2_500)] {
        let mut recipients = (1..=guardians)
            .map(|byte| (raw_account(byte), 1))
            .chain([(raw_account(30), 4), (fedi.clone(), 1)])
            .map(|(account, weight)| GuardianFeeRecipient::new(account.try_into().unwrap(), weight))
            .collect::<Vec<_>>();
        recipients.sort_by_key(|recipient| recipient.account.as_account().id());
        let list = canonical_guardian_fee_recipient_list(&recipients).unwrap();
        let mut fields = std::collections::BTreeMap::from([(
            GUARDIAN_FEE_RECIPIENTS_META_FIELD_KEY.to_owned(),
            serde_json::Value::String(list),
        )]);
        let needed = |fields: &_, ppm| fedi_min_fee_for_rate(fields, fedi.id(), ppm, 100);

        assert_eq!(needed(&fields, 100), minimum);
        assert_eq!(needed(&fields, crossover - 1), minimum);
        assert_eq!(needed(&fields, crossover), None);
        assert_eq!(needed(&fields, u64::MAX), None);
        // An account the list does not pay cannot have a minimum.
        assert_eq!(
            fedi_min_fee_for_rate(&fields, raw_account(32).id(), 100, 100),
            None
        );

        // Once recorded, it follows the published value at every rate.
        fields.insert(FEDI_MIN_FEE_META_FIELD_KEY.to_owned(), "stale".into());
        assert_eq!(needed(&fields, crossover), minimum);
    }
}

/// Requests from an FA that knows no minimum are byte-identical to older ones.
#[test]
fn an_unknown_fedi_minimum_stays_off_the_wire() {
    let secret = secp256k1::SecretKey::from_slice(&[2; 32]).unwrap();
    let request = SetMetaFieldRequest {
        ts: Timestamp(1),
        fa_id: FaId(
            secp256k1::PublicKey::from_secret_key(&secp256k1::SECP256K1, &secret)
                .x_only_public_key()
                .0,
        ),
        seat_id: SeatId::from(crate::QuoteId([3; 32])),
        expected_base: MetaConsensusBase::Absent,
        key: MetaFieldKey(GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY.to_owned()),
        value: MetaFieldValue("5000".to_owned()),
        expected_min_fedi_fee_ppm: None,
    };
    let encoded = serde_json::to_string(&request).unwrap();
    assert!(!encoded.contains("expected_min_fedi_fee_ppm"));
    assert_eq!(
        serde_json::from_str::<SetMetaFieldRequest>(&encoded).unwrap(),
        request
    );
}
