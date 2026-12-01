use super::*;
use crate::{FaId, FederationId, Locator, QuoteId, SeatId, SeatTransferGrant, SignedRequest};
use peerbadge_protocol::{
    HolderAuthorizationRequest, HolderContext, IssuerContext, PendingIssuance,
};
use secp256k1::Keypair;

fn key(byte: u8) -> Keypair {
    Keypair::from_seckey_slice(SECP256K1, &[byte; 32]).unwrap()
}

fn request() -> MgSignedRequest<TransferSeatRequest> {
    let destination = key(2);
    let fa = key(3);
    let grant = SeatTransferGrant {
        ts: Timestamp(1_000),
        fa_id: FaId(fa.x_only_public_key().0),
        federation_id: FederationId("test-federation".into()),
        source: Locator::new(
            iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[4; 32]).public()),
            key(5).x_only_public_key().0,
        ),
        source_seat_id: SeatId::from(QuoteId([6; 32])),
        destination_service_pubkey: destination.x_only_public_key().0,
        destination_seat_id: SeatId::from(QuoteId([7; 32])),
    };
    let mut signed = MgSignedRequest::create(
        &TransferSeatRequest {
            ts: Timestamp(1_000),
            destination_service_pubkey: destination.x_only_public_key().0,
            grant: SignedRequest::create(&grant, &fa).unwrap(),
        },
        &destination,
    )
    .unwrap();
    // A valid noncanonical payload proves conversion cannot parse/reserialize.
    let value: serde_json::Value = serde_json::from_slice(&signed.payload).unwrap();
    signed.payload = serde_json::to_vec_pretty(&value).unwrap();
    signed.manager_signature = ManagerSignature(SECP256K1.sign_schnorr(
        &manager_request_signing_digest("transfer_seat", &signed.payload),
        &destination,
    ));
    signed
}

fn envelope() -> HolderAuthorizationEnvelope {
    let issuer = IssuerContext::import_secret_key(
        &serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../domain/src/trust_score/issuer-secret-keys.json"
        )))
        .unwrap(),
    )
    .unwrap();
    let authority = issuer.issuer_authority(Vec::new()).unwrap();
    let holder = HolderContext::generate();
    let info = serde_json::json!({"schema":"fedi-trust-score-v1.0","trust_level":9});
    let (request, pending) = PendingIssuance::create_request(
        &authority.issuer.issuance_key,
        authority.issuer.issuer_id_pubkey.clone(),
        info.clone(),
        serde_json::json!(holder.public_key().to_string()),
    )
    .unwrap();
    let response = issuer.issue_credential(info, &request).unwrap();
    let credential = pending
        .finalize(&authority.issuer.issuance_key, &response)
        .unwrap();
    let subject = key(8).x_only_public_key().0.to_string().parse().unwrap();
    HolderAuthorizationEnvelope {
        holder_authorization: holder
            .authorize_credential_use_at_time(
                HolderAuthorizationRequest {
                    subject_pubkey: subject,
                },
                &credential,
                1_000,
            )
            .unwrap(),
        signed_credential: credential,
    }
}

fn proof(request: &MgSignedRequest<TransferSeatRequest>) -> DestinationAdmissionProof {
    let envelope = envelope();
    DestinationAdmissionProof {
        version: 1,
        signature: ManagerSignature(SECP256K1.sign_schnorr(
            &DestinationAdmissionProof::signing_digest(request, &envelope).unwrap(),
            &key(8),
        )),
        holder_authorization: envelope,
    }
}

fn cbor<T: serde::Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).unwrap();
    bytes
}

#[test]
fn cbor_preserves_exact_signed_bytes_and_binary_fields() {
    let signed = request();
    let call = TransferSeatCall::new(signed.clone(), Some(proof(&signed)));
    let new_bytes = cbor(&call);
    let decoded: TransferSeatCall = ciborium::from_reader(&new_bytes[..]).unwrap();
    assert_eq!(decoded.request.payload, signed.payload);
    SECP256K1
        .verify_schnorr(
            &decoded.request.manager_signature.0,
            &manager_request_signing_digest("transfer_seat", &decoded.request.payload),
            &decoded.request.service_pubkey,
        )
        .unwrap();
    let value: ciborium::Value = ciborium::from_reader(&new_bytes[..]).unwrap();
    let fields = value
        .as_map()
        .unwrap()
        .iter()
        .find(|(key, _)| key.as_text() == Some("request"))
        .unwrap()
        .1
        .as_map()
        .unwrap();
    let key = &fields
        .iter()
        .find(|(k, _)| k.as_text() == Some("service_pubkey"))
        .unwrap()
        .1;
    assert_eq!(key.as_array().unwrap().len(), 32);
    let call: TransferSeatCall = ciborium::from_reader(&new_bytes[..]).unwrap();
    call.verify(Timestamp(1_000))
        .unwrap()
        .1
        .verify_subject()
        .unwrap();
}

#[test]
fn proof_binds_exact_request_and_envelope_and_never_repairs_service_auth() {
    let signed = request();
    let proof = proof(&signed);
    TransferSeatCall::new(signed.clone(), Some(proof.clone()))
        .verify(Timestamp(1_000))
        .unwrap()
        .1
        .verify_subject()
        .unwrap();
    let mut changed = signed.clone();
    let mut payload = changed.verify(Timestamp(1_000)).unwrap();
    payload.ts = Timestamp(1_001);
    changed = MgSignedRequest::create(&payload, &key(2)).unwrap();
    assert!(
        TransferSeatCall::new(changed, Some(proof.clone()))
            .verify(Timestamp(1_001))
            .unwrap()
            .1
            .verify_subject()
            .is_err()
    );
    let mut modified = proof.clone();
    modified
        .holder_authorization
        .holder_authorization
        .authorization
        .subject_pubkey
        .0 = key(9).x_only_public_key().0.to_string().parse().unwrap();
    assert!(
        TransferSeatCall::new(signed.clone(), Some(modified))
            .verify(Timestamp(1_000))
            .unwrap()
            .1
            .verify_subject()
            .is_err()
    );
    let mut oversized = proof.clone();
    oversized
        .holder_authorization
        .signed_credential
        .credential
        .blind_msg = serde_json::json!("x".repeat(DESTINATION_ADMISSION_MAX_BYTES));
    oversized.signature = ManagerSignature(
        SECP256K1.sign_schnorr(
            &DestinationAdmissionProof::signing_digest(&signed, &oversized.holder_authorization)
                .unwrap(),
            &key(8),
        ),
    );
    assert!(
        TransferSeatCall::new(signed.clone(), Some(oversized))
            .verify(Timestamp(1_000))
            .unwrap()
            .1
            .verify_subject()
            .is_err()
    );
    let mut modified = proof.clone();
    modified.version = 2;
    assert!(
        TransferSeatCall::new(signed.clone(), Some(modified))
            .verify(Timestamp(1_000))
            .unwrap()
            .1
            .verify_subject()
            .is_err()
    );
    assert!(
        TransferSeatCall::new(signed.clone(), Some(proof.clone()))
            .verify(Timestamp(4_601))
            .is_err()
    );
    let mut invalid = signed.clone();
    invalid.manager_signature = ManagerSignature(SECP256K1.sign_schnorr(&[0; 32], &key(2)));
    assert!(
        TransferSeatCall::new(invalid, Some(proof))
            .verify(Timestamp(1_000))
            .is_err()
    );
}

#[test]
fn duplicate_fields_reject_and_missing_or_null_proof_decode_as_none() {
    let signed = request();
    let call = TransferSeatCall::new(signed.clone(), Some(proof(&signed)));
    let value: ciborium::Value = ciborium::from_reader(&cbor(&call)[..]).unwrap();
    for name in ["request", "destination_proof"] {
        let mut fields = value.as_map().unwrap().clone();
        let duplicate = fields
            .iter()
            .find(|(k, _)| k.as_text() == Some(name))
            .unwrap()
            .clone();
        fields.push(duplicate);
        assert!(
            ciborium::from_reader::<TransferSeatCall, _>(&cbor(&ciborium::Value::Map(fields))[..])
                .is_err()
        );
    }
    let mut fields = value.as_map().unwrap().clone();
    fields
        .iter_mut()
        .find(|(k, _)| k.as_text() == Some("destination_proof"))
        .unwrap()
        .1 = ciborium::Value::Null;
    let mut missing = fields.clone();
    missing.retain(|(key, _)| key.as_text() != Some("destination_proof"));
    for fields in [fields, missing] {
        let decoded: TransferSeatCall =
            ciborium::from_reader(&cbor(&ciborium::Value::Map(fields))[..]).unwrap();
        assert!(decoded.destination_proof.is_none());
        // The service signature still authenticates the request, but there is
        // no subject approval for a badge-checking source to accept.
        assert!(
            decoded
                .verify(Timestamp(1_000))
                .unwrap()
                .1
                .verify_subject()
                .is_err()
        );
    }
}

/// The call as releases before `CODE_SEAT_TRANSFER_API_VERSION` decode it.
#[derive(serde::Serialize, serde::Deserialize)]
struct RequiredProofTransferSeatCall {
    request: MgSignedRequest<TransferSeatRequest>,
    destination_proof: DestinationAdmissionProof,
}

/// A call with a proof keeps the earlier wire shape byte for byte, so a
/// badged destination still pulls from an earlier source; a call without
/// one is left out of that shape, and an earlier source refuses it.
#[test]
fn proof_carrying_calls_keep_the_required_proof_wire_shape() {
    let signed = request();
    let proof = proof(&signed);
    let call = TransferSeatCall::new(signed.clone(), Some(proof.clone()));
    let old = RequiredProofTransferSeatCall {
        request: signed.clone(),
        destination_proof: proof,
    };
    assert_eq!(cbor(&call), cbor(&old));
    let decoded: RequiredProofTransferSeatCall = ciborium::from_reader(&cbor(&call)[..]).unwrap();
    assert_eq!(decoded.request.payload, signed.payload);

    let proofless = TransferSeatCall::new(signed, None);
    let value: ciborium::Value = ciborium::from_reader(&cbor(&proofless)[..]).unwrap();
    assert!(
        value
            .as_map()
            .unwrap()
            .iter()
            .all(|(key, _)| key.as_text() != Some("destination_proof")),
        "a call without a proof leaves the field out"
    );
    assert!(
        ciborium::from_reader::<RequiredProofTransferSeatCall, _>(&cbor(&proofless)[..]).is_err()
    );
}

#[fedi_iroh_rpc::service]
trait NewTransferService {
    async fn transfer_seat(
        &self,
        request: TransferSeatCall,
    ) -> crate::FmResult<crate::TransferSeatResponse>;
}

#[derive(Clone)]
struct NewSource;

/// Send malformed envelopes through the actual generated RPC transport.
#[fedi_iroh_rpc::service]
#[allow(dead_code)]
trait MalformedTransferService {
    async fn transfer_seat(
        &self,
        request: ciborium::Value,
    ) -> crate::FmResult<crate::TransferSeatResponse>;
}

impl NewTransferService for NewSource {
    async fn transfer_seat(
        &self,
        request: TransferSeatCall,
    ) -> crate::FmResult<crate::TransferSeatResponse> {
        request.verify(Timestamp(1_000))?.1.verify_subject()?;
        Err(crate::ManifoldGuardianError::AwaitingBackup)
    }
}

#[tokio::test]
async fn generated_rpc_authenticates_required_proof() {
    use fedi_iroh_rpc::IrohProtocol;
    use iroh::{Endpoint, endpoint::presets, protocol::Router};
    const NEW: &[u8] = b"test-new-transfer";
    let endpoint = Endpoint::bind(presets::N0DisableRelay).await.unwrap();
    let router = Router::builder(endpoint)
        .accept(
            NEW,
            IrohProtocol::new(NewTransferServiceServer::new(NewSource)),
        )
        .spawn();
    let client = Endpoint::bind(presets::N0DisableRelay).await.unwrap();
    let connection = client.connect(router.endpoint().addr(), NEW).await.unwrap();
    // Exercise the real generated MG client against the proof-validating server.
    let signed = request();
    let response = crate::ManifoldGuardianServiceClient::new(connection)
        .transport()
        .transfer_seat(TransferSeatCall::new(signed.clone(), Some(proof(&signed))))
        .await
        .unwrap();
    assert_eq!(
        response.unwrap_err(),
        crate::ManifoldGuardianError::AwaitingBackup
    );
    let call = TransferSeatCall::new(signed.clone(), Some(proof(&signed)));
    let value: ciborium::Value = ciborium::from_reader(&cbor(&call)[..]).unwrap();
    for null in [false, true] {
        let mut fields = value.as_map().unwrap().clone();
        fields.retain(|(key, _)| key.as_text() != Some("destination_proof"));
        if null {
            fields.push(("destination_proof".into(), ciborium::Value::Null));
        }
        let connection = client.connect(router.endpoint().addr(), NEW).await.unwrap();
        assert_eq!(
            MalformedTransferServiceClient::new(connection)
                .transport()
                .transfer_seat(ciborium::Value::Map(fields))
                .await
                .unwrap()
                .unwrap_err(),
            crate::ManifoldGuardianError::Unauthorized,
            "missing and null proof decode, and fail subject verification"
        );
    }
    router.shutdown().await.unwrap();
    client.close().await;
}
