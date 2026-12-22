//! The recipient value is written by a different codebase, so these pin what
//! this MG concludes about its own share from each shape that codebase can
//! produce — including the shapes it refuses, which must never look like a
//! share we hold.

use bitcoin::secp256k1::{PublicKey, SECP256K1, SecretKey};
use stability_pool_client::common::{Account, AccountType};

use super::*;

fn account(byte: u8) -> Account {
    let key = PublicKey::from_secret_key(
        SECP256K1,
        &SecretKey::from_slice(&[byte; 32]).expect("fixed test scalar is valid"),
    );
    Account::single(key, AccountType::BtcDepositor)
}

fn list(entries: &[(&Account, u64)]) -> String {
    let recipients: Vec<_> = entries
        .iter()
        .map(|(account, weight)| {
            serde_json::json!({
                "account": account,
                "weight": weight,
            })
        })
        .collect();
    serde_json::json!({ "version": 1, "recipients": recipients }).to_string()
}

#[test]
fn reads_our_weight_out_of_the_list() {
    let (ours, peer) = (account(0x11), account(0x22));
    let value = list(&[(&ours, 3), (&peer, 1)]);

    assert_eq!(our_share_of(&value, ours.id()), Some((3, 4)));
    assert_eq!(our_share_of(&value, peer.id()), Some((1, 4)));
}

#[test]
fn a_list_without_us_is_no_share() {
    let value = list(&[(&account(0x22), 1)]);
    assert_eq!(our_share_of(&value, account(0x11).id()), None);
}

/// One bare account with no weights holds the whole share.
#[test]
fn the_single_account_form_reads_as_one_whole_share() {
    let ours = account(0x11);
    let value = serde_json::to_string(&ours).expect("serialize account");

    assert_eq!(our_share_of(&value, ours.id()), Some((1, 1)));
    assert_eq!(our_share_of(&value, account(0x22).id()), None);
}

/// Values the payer refuses pay nobody, so concluding a share from one would
/// tell the operator it is being paid when it is not.
#[test]
fn values_the_payer_refuses_are_not_a_share() {
    let ours = account(0x11);
    let future_version = serde_json::json!({
        "version": 2,
        "recipients": [{ "account": ours, "weight": 1 }],
    })
    .to_string();
    assert_eq!(our_share_of(&future_version, ours.id()), None);

    let zero_weight = list(&[(&ours, 0)]);
    assert_eq!(our_share_of(&zero_weight, ours.id()), None);

    let empty = serde_json::json!({ "version": 1, "recipients": [] }).to_string();
    assert_eq!(our_share_of(&empty, ours.id()), None);

    assert_eq!(our_share_of("not json at all", ours.id()), None);
}

#[test]
fn validation_matches_the_payers_complete_policy() {
    let (ours, peer) = (account(0x11), account(0x22));
    assert_eq!(
        validate_fee_policy(Some(MAX_SEND_PPM + 1), Some(&list(&[(&ours, 1)])))
            .unwrap_err()
            .to_string(),
        format!("guardian-fee rate exceeds the payer cap of {MAX_SEND_PPM} ppm")
    );
    assert!(matches!(
        validate_fee_policy(Some(1), None),
        Err(FeePolicyError::Incomplete)
    ));
    assert!(matches!(
        validate_fee_policy(None, Some(&list(&[(&ours, 1)]))),
        Err(FeePolicyError::Incomplete)
    ));
    assert!(matches!(
        validate_fee_policy(
            Some(1),
            Some(
                &serde_json::json!({
                    "version": 2,
                    "recipients": [{ "account": ours, "weight": 1 }],
                })
                .to_string()
            )
        ),
        Err(FeePolicyError::InvalidRecipients)
    ));
    // A zero weight anywhere invalidates the whole list, not only our entry.
    assert!(matches!(
        validate_fee_policy(Some(1), Some(&list(&[(&ours, 1), (&peer, 0)]))),
        Err(FeePolicyError::InvalidRecipients)
    ));
    assert!(matches!(
        validate_fee_policy(Some(1), Some(r#"{"version":1,"recipients":[]}"#)),
        Err(FeePolicyError::InvalidRecipients)
    ));
    let accounts: Vec<Account> = (1..=MAX_RECIPIENTS as u8 + 1).map(account).collect();
    let entries: Vec<(&Account, u64)> = accounts.iter().map(|account| (account, 1)).collect();
    assert!(matches!(
        validate_fee_policy(Some(1), Some(&list(&entries))),
        Err(FeePolicyError::InvalidRecipients)
    ));
    assert!(matches!(
        validate_fee_policy(Some(1), Some(&list(&[(&ours, u64::MAX), (&peer, 2)]))),
        Err(FeePolicyError::InvalidRecipients)
    ));
}

#[test]
fn payer_ignored_recipient_fields_do_not_make_a_policy_unreadable() {
    let ours = account(0x11);
    let value = serde_json::json!({
        "version": 1,
        "recipients": [{
            "account": ours,
            "account_id": "obsolete-and-wrong",
            "future_field": true,
            "weight": 1,
        }],
    })
    .to_string();

    assert_eq!(our_share_of(&value, ours.id()), Some((1, 1)));
}

#[test]
fn policy_reader_derives_a_view_from_the_consensus_meta_map() {
    let (ours, peer) = (account(0x11), account(0x22));
    let recipients = list(&[(&ours, 3), (&peer, 1)]);
    let meta = std::collections::BTreeMap::from([
        (SEND_PPM_META_KEY.to_owned(), "1000".into()),
        (
            REMITTANCE_ACCOUNT_META_KEY.to_owned(),
            recipients.clone().into(),
        ),
    ]);

    assert_eq!(
        fee_policy_from_meta(&meta, ours.id(), false).unwrap(),
        FeePolicy::Configured {
            send_ppm: 1_000,
            recipients,
            our_share: Some((3, 4)),
            fedi_min_fee_ppm: None,
            live_policy_matches: false,
        }
    );
}

#[test]
fn policy_reader_distinguishes_unset_from_malformed_fee_metadata() {
    let ours = account(0x11);
    assert_eq!(
        fee_policy_from_meta(&std::collections::BTreeMap::new(), ours.id(), true).unwrap(),
        FeePolicy::Unset
    );
    assert!(matches!(
        fee_policy_from_meta(
            &std::collections::BTreeMap::from([(
                SEND_PPM_META_KEY.to_owned(),
                serde_json::Value::String("bad".to_owned()),
            )]),
            ours.id(),
            false,
        ),
        Err(FeePolicyError::InvalidSendPpm)
    ));
    assert!(matches!(
        fee_policy_from_meta(
            &std::collections::BTreeMap::from([(
                SEND_PPM_META_KEY.to_owned(),
                serde_json::json!(1000),
            )]),
            ours.id(),
            false,
        ),
        Err(FeePolicyError::NonStringValue)
    ));
}

/// A list longer than the payer honours is refused there, so this end must not
/// report a share the payer will never send.
#[test]
fn an_over_long_list_is_not_a_share() {
    let accounts: Vec<Account> = (1..=MAX_RECIPIENTS as u8 + 1).map(account).collect();
    let entries: Vec<(&Account, u64)> = accounts.iter().map(|account| (account, 1)).collect();
    assert!(entries.len() > MAX_RECIPIENTS);

    assert_eq!(our_share_of(&list(&entries), accounts[0].id()), None);
}

/// Weights that would overflow the total must not wrap into a plausible share.
#[test]
fn overflowing_weights_are_not_a_share() {
    let (ours, peer) = (account(0x11), account(0x22));
    let value = list(&[(&ours, u64::MAX), (&peer, 2)]);

    assert_eq!(our_share_of(&value, ours.id()), None);
}

#[test]
fn share_policy_requires_the_live_split_and_our_compiled_weight() {
    let unset = FeePolicy::Unset;
    assert!(unset.share_matches_policy());

    let expected = FeePolicy::Configured {
        send_ppm: 1_000,
        recipients: String::new(),
        our_share: Some((GUARDIAN_RECIPIENT_WEIGHT, 7)),
        fedi_min_fee_ppm: None,
        live_policy_matches: true,
    };
    assert!(expected.share_matches_policy());

    assert!(
        !FeePolicy::Configured {
            send_ppm: 1_000,
            recipients: String::new(),
            our_share: Some((GUARDIAN_RECIPIENT_WEIGHT, 7)),
            fedi_min_fee_ppm: None,
            live_policy_matches: false,
        }
        .share_matches_policy()
    );
    assert!(
        !FeePolicy::Configured {
            send_ppm: 1_000,
            recipients: String::new(),
            our_share: None,
            fedi_min_fee_ppm: None,
            live_policy_matches: true,
        }
        .share_matches_policy()
    );
}

/// The proposal policy is the only thing standing between an FA's proposal
/// and this MG's vote, so each way it can refuse is pinned here rather than
/// only through the seat that calls it.
#[test]
fn a_proposal_must_pay_the_complete_authenticated_split() {
    let (ours, peer, fi, guardian_verification_fee_account) =
        (account(0x11), account(0x22), account(0x30), account(0x31));
    let proposal = |entries: &[(&Account, u64)]| {
        let mut recipients = entries
            .iter()
            .map(|(account, weight)| {
                GuardianFeeRecipient::new((*account).clone().try_into().unwrap(), *weight)
            })
            .collect::<Vec<_>>();
        recipients.sort_by_key(|recipient| recipient.account.as_account().id());
        recipients
    };

    let fixed = proposal(&[
        (&ours, GUARDIAN_RECIPIENT_WEIGHT),
        (&peer, GUARDIAN_RECIPIENT_WEIGHT),
        (&fi, FA_RECIPIENT_WEIGHT),
        (
            &guardian_verification_fee_account,
            GUARDIAN_VERIFICATION_FEE_WEIGHT,
        ),
    ]);
    let guardians = vec![ours.clone(), peer.clone()];
    assert!(canonical_proposal(1, &fixed, &guardians, &guardian_verification_fee_account).is_ok());

    assert!(matches!(
        canonical_proposal(
            1,
            &fixed,
            &[ours.clone(), peer.clone(), account(0x23)],
            &guardian_verification_fee_account
        ),
        Err(FeePolicyError::InvalidSplit {
            expected: 5,
            got: 4
        })
    ));
    assert!(matches!(
        canonical_proposal(
            1,
            &proposal(&[
                (&ours, 1),
                (&peer, 1),
                (&fi, 5),
                (&guardian_verification_fee_account, 1)
            ]),
            &guardians,
            &guardian_verification_fee_account,
        ),
        Err(FeePolicyError::InvalidSplit { .. })
    ));

    assert!(matches!(
        canonical_proposal(
            1,
            &proposal(&[
                (&peer, 1),
                (&account(0x23), 1),
                (&fi, 4),
                (&guardian_verification_fee_account, 1)
            ]),
            &guardians,
            &guardian_verification_fee_account,
        ),
        Err(FeePolicyError::InvalidSplit { .. })
    ));

    // FA and MG identities are disjoint by construction, so a combined
    // weight-five FA-guardian entry is refused like any other wrong weight.
    let fa_guardian = proposal(&[
        (&ours, FA_RECIPIENT_WEIGHT + GUARDIAN_RECIPIENT_WEIGHT),
        (&peer, GUARDIAN_RECIPIENT_WEIGHT),
        (
            &guardian_verification_fee_account,
            GUARDIAN_VERIFICATION_FEE_WEIGHT,
        ),
    ]);
    assert!(matches!(
        canonical_proposal(
            1,
            &fa_guardian,
            &guardians,
            &guardian_verification_fee_account
        ),
        Err(FeePolicyError::InvalidSplit { .. })
    ));

    let mut duplicate = fixed.clone();
    duplicate[1] = duplicate[0].clone();
    assert!(matches!(
        canonical_proposal(
            1,
            &duplicate,
            &guardians,
            &guardian_verification_fee_account
        ),
        Err(FeePolicyError::InvalidRecipients)
    ));

    assert!(matches!(
        canonical_proposal(
            MAX_SEND_PPM + 1,
            &fixed,
            &guardians,
            &guardian_verification_fee_account
        ),
        Err(FeePolicyError::SendPpmTooHigh)
    ));
    assert!(
        canonical_proposal(
            MAX_SEND_PPM,
            &fixed,
            &guardians,
            &guardian_verification_fee_account
        )
        .is_ok()
    );
}

/// The published floor gates a *new* proposal and only a new proposal. These
/// pin both halves, because the second half is what keeps an existing
/// federation maintainable after the published minimum rises.
#[test]
fn the_published_minimum_gates_new_proposals_only() {
    let (ours, peer, fi, guardian_verification_fee_account) =
        (account(0x11), account(0x22), account(0x30), account(0x31));
    let mut recipients = [
        (&ours, GUARDIAN_RECIPIENT_WEIGHT),
        (&peer, GUARDIAN_RECIPIENT_WEIGHT),
        (&fi, FA_RECIPIENT_WEIGHT),
        (
            &guardian_verification_fee_account,
            GUARDIAN_VERIFICATION_FEE_WEIGHT,
        ),
    ]
    .iter()
    .map(|(account, weight)| {
        GuardianFeeRecipient::new((*account).clone().try_into().unwrap(), *weight)
    })
    .collect::<Vec<_>>();
    recipients.sort_by_key(|recipient| recipient.account.as_account().id());
    let guardians = vec![ours.clone(), peer.clone()];
    let minimum = fedi_decentralized_domain::DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM;

    // At the floor, and anywhere above it, is a proposal this MG will vote for.
    assert!(prevalidate_guardian_fee_rate(minimum, minimum).is_ok());
    assert!(prevalidate_guardian_fee_rate(minimum + 1, minimum).is_ok());
    assert!(prevalidate_guardian_fee_rate(MAX_SEND_PPM, minimum).is_ok());

    // Below it — including zero — a proposal is refused.
    for send_ppm in [0, 1, minimum - 1] {
        assert!(matches!(
            prevalidate_guardian_fee_rate(send_ppm, minimum),
            Err(FeePolicyError::SendPpmTooLow { minimum: reported }) if reported == minimum
        ));
    }

    // Both bounds still apply together: the ceiling is checked first.
    assert!(matches!(
        prevalidate_guardian_fee_rate(MAX_SEND_PPM + 1, minimum),
        Err(FeePolicyError::SendPpmTooHigh)
    ));

    // The carry-forward and read paths pass no floor, so a rate agreed before
    // the floor was raised stays a valid canonical value. Without this, an
    // unrelated meta write on such a federation could not be voted for at all.
    for send_ppm in [0, 1, minimum - 1] {
        let value = canonical_proposal(
            send_ppm,
            &recipients,
            &guardians,
            &guardian_verification_fee_account,
        )
        .expect("a sub-minimum rate is still a canonical fee policy");
        validate_live_fee_policy_split(
            send_ppm,
            &value,
            &guardians,
            &guardian_verification_fee_account,
        )
        .expect("revalidating a carried sub-minimum policy must not apply the floor");
        assert!(matches!(
            fee_policy_from_meta(
                &std::collections::BTreeMap::from([
                    (SEND_PPM_META_KEY.to_owned(), send_ppm.to_string().into()),
                    (REMITTANCE_ACCOUNT_META_KEY.to_owned(), value.into()),
                ]),
                ours.id(),
                false,
            )
            .unwrap(),
            FeePolicy::Configured { .. }
        ));
    }
}

fn fee_fields(
    guardians: u8,
    fedi: &Account,
    minimum: Option<FediMinFee>,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let accounts = (1..=guardians).map(account).collect::<Vec<_>>();
    let recipients = canonical_formation_proposal(5_000, &accounts, &account(0x30), fedi).unwrap();
    let mut fields = std::collections::BTreeMap::from([(
        REMITTANCE_ACCOUNT_META_KEY.to_owned(),
        recipients.into(),
    )]);
    if let Some(minimum) = minimum {
        fields.insert(
            FEDI_MIN_FEE_META_FIELD_KEY.to_owned(),
            minimum.canonical_string().unwrap().into(),
        );
    }
    fields
}

fn requirements(fedi: &Account) -> FeeRequirements {
    FeeRequirements {
        min_send_ppm: 1_500,
        min_fedi_fee_ppm: 100,
        fedi_account: Some(fedi.clone()),
    }
}

#[test]
fn the_rate_floor_depends_on_who_brought_the_guardians() {
    let fedi = account(0x31);
    let fields = fee_fields(4, &fedi, Some(FediMinFee::new(fedi.id(), 100)));
    let required = requirements(&fedi);

    required.validate_rate(100, &fields, true).unwrap();
    assert!(matches!(
        required.validate_rate(99, &fields, true),
        Err(FeePolicyError::SendPpmTooLow { minimum: 100 })
    ));
    required.validate_rate(1_500, &fields, false).unwrap();
    assert!(matches!(
        required.validate_rate(1_499, &fields, false),
        Err(FeePolicyError::SendPpmTooLow { minimum: 1_500 })
    ));

    // Fedi's minimum binds every federation once it passes the ordinary floor.
    let raised = FeeRequirements {
        min_fedi_fee_ppm: 2_000,
        ..required
    };
    assert!(matches!(
        raised.validate_rate(1_999, &fields, false),
        Err(FeePolicyError::SendPpmTooLow { minimum: 2_000 })
    ));
}

#[test]
fn a_rate_below_the_crossover_needs_the_recorded_minimum() {
    let fedi = account(0x31);
    let required = requirements(&fedi);

    // Four guardians: Fedi's weighted share reaches 100 ppm at 900 ppm.
    let unrecorded = fee_fields(4, &fedi, None);
    required.validate_rate(900, &unrecorded, true).unwrap();
    // Thirteen guardians: the crossover is above the ordinary floor.
    let large = fee_fields(13, &fedi, None);
    required.validate_rate(1_800, &large, false).unwrap();

    for (rate, fields, byo) in [
        (899, unrecorded, true),
        (1_799, large, false),
        (
            899,
            fee_fields(4, &fedi, Some(FediMinFee::new(fedi.id(), 99))),
            true,
        ),
        (
            899,
            fee_fields(4, &fedi, Some(FediMinFee::new(account(1).id(), 100))),
            true,
        ),
    ] {
        assert!(matches!(
            required.validate_rate(rate, &fields, byo),
            Err(FeePolicyError::FediMinFeeMissing { minimum: 100 })
        ));
    }

    // A minimum recorded before the published one was lowered still suffices.
    let higher = fee_fields(4, &fedi, Some(FediMinFee::new(fedi.id(), 200)));
    required.validate_rate(100, &higher, true).unwrap();
}

/// A higher minimum would move the other guardians' share to Fedi, so the FA
/// may record only the published amount, for the account the list pays.
#[test]
fn only_the_published_minimum_for_fedis_account_is_admitted() {
    let fedi = account(0x31);
    let fields = fee_fields(4, &fedi, None);
    let required = requirements(&fedi);
    let value = |id, ppm| FediMinFee::new(id, ppm).canonical_string().unwrap();

    required
        .validate_fedi_min_fee(&value(fedi.id(), 100), &fields)
        .unwrap();
    for ppm in [99, 101, MAX_SEND_PPM] {
        assert!(matches!(
            required.validate_fedi_min_fee(&value(fedi.id(), ppm), &fields),
            Err(FeePolicyError::FediMinFeeNotPublished { published: 100 })
        ));
    }
    assert!(matches!(
        required.validate_fedi_min_fee(&value(account(1).id(), 100), &fields),
        Err(FeePolicyError::FediMinFeeAccount)
    ));
    // The list does not pay the configured account.
    let other = requirements(&account(0x32));
    assert!(matches!(
        other.validate_fedi_min_fee(&value(account(0x32).id(), 100), &fields),
        Err(FeePolicyError::FediMinFeeAccount)
    ));
    let unset = FeeRequirements {
        fedi_account: None,
        ..required
    };
    assert!(matches!(
        unset.validate_fedi_min_fee(&value(fedi.id(), 100), &fields),
        Err(FeePolicyError::FediMinFeeAccount)
    ));
}

#[test]
fn the_operator_view_carries_fedis_recorded_minimum() {
    let fedi = account(0x31);
    let mut fields = fee_fields(4, &fedi, Some(FediMinFee::new(fedi.id(), 100)));
    fields.insert(SEND_PPM_META_KEY.to_owned(), "100".into());
    assert!(matches!(
        fee_policy_from_meta(&fields, account(1).id(), true).unwrap(),
        FeePolicy::Configured {
            our_share: Some((1, 9)),
            fedi_min_fee_ppm: Some(100),
            ..
        }
    ));
}
