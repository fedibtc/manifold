//! A member of a code-based federation recovers their seed through guardians
//! whose operators approve from linked phones
//! ([`SPEC-guardian-link`](../../../mg/specs/SPEC-guardian-link.md) *Social
//! recovery*). The member backs up to the federation's `fedi-social` module and
//! starts a recovery. Each phone links to its MG with the dashboard's one-time
//! offer, watches the member's video through it, and approves; the MG calls its
//! seat's `fedimintd` with the seat's own API password. The member then
//! decrypts their seed from the shares the approving guardians released.

use std::collections::BTreeMap;

use fedi_decentralized_domain::ProtocolV1;
use fedi_decentralized_service_manifold_guardian::{
    ApproveSocialRecoveryRequest, DkgCompletionCallback, DkgCompletionCallbackInput,
    GUARDIAN_LINK_ALPN, GetSocialRecoveryVideoRequest, GuardianLinkError, GuardianLinkInvite,
    GuardianLinkService as _, GuardianLinkServiceClient, LinkDeviceRequest, SocialRecoveryId,
};
use fedi_social_server::common::KIND as FEDI_SOCIAL_KIND;
use fedi_social_server::common::common::{
    BackupId, BackupRequest, DoubleEncryptedData, EncryptedRecoveryShare, RecoveryId,
    RecoveryRequest, SerdeEncodable, VerificationDocument,
};
use fedi_social_server::common::config::FediSocialClientConfig;
use fedimint_api_client::api::{DynGlobalApi, DynModuleApi};
use fedimint_connectors::ConnectorRegistry;
use fedimint_core::PeerId;
use fedimint_core::core::ModuleInstanceId;
use fedimint_core::encoding::Decodable as _;
use fedimint_core::module::ApiRequestErased;
use fedimint_core::module::registry::ModuleDecoderRegistry;
use fedimint_core::secp256k1::{Keypair, SECP256K1};
use fedimint_core::util::SafeUrl;

use super::*;

/// What the member backed up and gets back.
const SEED_PHRASE: &str = "member seed phrase recovered through linked guardians";

/// Back up and recover a member of the federation `member` joined, approving
/// through phones linked to the first MGs at `locators`, as many as the
/// module's threshold needs. Every MG runs with a push gateway at
/// `callback_origin`, which a link's hook must sit under.
pub(super) async fn recover_member_through_linked_guardians(
    manifold_guardian_bin: &Path,
    temp: &Path,
    locators: &[String],
    port_base: u16,
    callback_origin: &str,
    member: &FedimintCli<'_>,
) -> anyhow::Result<()> {
    let client_config = member
        .run_json(&["dev", "config"], Duration::from_secs(30))
        .await?;
    let (module_id, config) = fedi_social_module(&client_config)?;
    let api = DynGlobalApi::new(
        ConnectorRegistry::build_from_client_defaults().bind().await,
        guardian_apis(&client_config, port_base, locators.len())?,
        None,
    )
    .with_module(module_id);
    let pk_set = &config.federation_pk_set;
    let needed = pk_set.threshold() + 1;
    anyhow::ensure!(
        needed < locators.len(),
        "some guardian approves nothing: {needed} of {} needed",
        locators.len()
    );

    // The member backs up their seed and their video, then starts a recovery
    // from their recovery file's key with a fresh session key.
    let video: Vec<u8> = (0..4096_u32).map(|i| (i % 251) as u8).collect();
    let document = VerificationDocument::from_raw(&video);
    let member_key = Keypair::from_seckey_slice(SECP256K1, &[0x5e; 32])?;
    let personal_key = || fedimint_aead::get_encryption_key("member", "social-recovery-e2e");
    let seed =
        DoubleEncryptedData::encrypt(SEED_PHRASE.to_owned(), personal_key()?, pk_set.public_key());
    let backup = BackupRequest {
        id: BackupId(member_key.public_key()),
        timestamp: fedimint_core::time::now(),
        verification_doc_hash: document.id(),
        double_encrypted_seed: seed.clone(),
    }
    .sign(&member_key)?;
    let session_key = fedimint_threshold_crypto::SecretKey::random();
    let recovery_id = RecoveryId(member_key.public_key());
    let recovery = RecoveryRequest {
        id: recovery_id,
        timestamp: fedimint_core::time::now(),
        recovery_session_encryption_key: SerdeEncodable(session_key.public_key()),
        verification_doc: document,
    }
    .sign(&member_key)?;
    for peer in 0..locators.len() {
        social_api(&api, peer, "backup", serde_json::to_value(&backup)?).await?;
    }
    for peer in 0..locators.len() {
        social_api(&api, peer, "recover", serde_json::to_value(&recovery)?).await?;
    }
    let wire_id: SocialRecoveryId = recovery_id.0.to_string().parse()?;

    for (index, locator) in locators.iter().enumerate().take(needed) {
        let phone = phone_endpoint(u8::try_from(index)?).await?;
        let client = link_phone(
            manifold_guardian_bin,
            temp,
            index,
            locator,
            callback_origin,
            &phone,
        )
        .await?;
        let watched = client
            .get_social_recovery_video(GetSocialRecoveryVideoRequest {
                version: ProtocolV1,
                recovery_id: wire_id,
            })
            .await
            .map_err(|error| anyhow::anyhow!("MG {index} serves the video: {error:?}"))?;
        anyhow::ensure!(
            watched.video == video,
            "MG {index} serves the member's video as recorded"
        );
        client
            .approve_social_recovery(ApproveSocialRecoveryRequest {
                version: ProtocolV1,
                recovery_id: wire_id,
            })
            .await
            .map_err(|error| anyhow::anyhow!("MG {index} approves: {error:?}"))?;
        if index == 0 {
            // Another phone gets nothing from a linked MG.
            let stranger = phone_endpoint(u8::MAX).await?;
            let refused = dial_guardian_link(&stranger, locator)
                .await?
                .get_social_recovery_video(GetSocialRecoveryVideoRequest {
                    version: ProtocolV1,
                    recovery_id: wire_id,
                })
                .await;
            anyhow::ensure!(
                refused.as_ref().err() == Some(&GuardianLinkError::NotLinked),
                "MG {index} refuses the video to a phone it did not link: {:?}",
                refused.map(|response| response.video.len())
            );
            stranger.close().await;
        }
        phone.close().await;
    }

    // Exactly the guardians whose phones approved released a share, and
    // those shares give the member back their seed.
    let mut shares = Vec::new();
    for peer in 0..locators.len() {
        let share: Option<EncryptedRecoveryShare> = serde_json::from_value(
            social_api(
                &api,
                peer,
                "decryption_share",
                serde_json::to_value(recovery_id)?,
            )
            .await?,
        )?;
        if let Some(share) = share {
            shares.push((
                PeerId::from(u16::try_from(peer)?),
                share.decrypt_with(&session_key)?,
            ));
        }
    }
    anyhow::ensure!(
        shares.len() == needed,
        "{needed} guardians approved, {} released a share",
        shares.len()
    );
    let recovered: String = seed.decrypt(
        pk_set,
        &personal_key()?,
        shares.iter().map(|(peer, share)| (*peer, share)),
    )?;
    anyhow::ensure!(recovered == SEED_PHRASE, "the member recovers their seed");
    Ok(())
}

/// The `fedi-social` instance of the member's federation and its client
/// config, which `fedimint-cli` holds undecoded.
fn fedi_social_module(
    client_config: &serde_json::Value,
) -> anyhow::Result<(ModuleInstanceId, FediSocialClientConfig)> {
    let modules = client_config["modules"]
        .as_object()
        .with_context(|| format!("the client config lists modules: {client_config}"))?;
    let (id, module) = modules
        .iter()
        .find(|(_, module)| module["kind"] == FEDI_SOCIAL_KIND.as_str())
        .with_context(|| format!("the federation has fedi-social: {client_config}"))?;
    let encoded = hex::decode(
        module["unknown_module_hex"]
            .as_str()
            .with_context(|| format!("fedimint-cli holds fedi-social undecoded: {module}"))?,
    )?;
    // An undecoded module config is its instance id, then its encoding.
    let decoders = ModuleDecoderRegistry::default();
    let mut reader = encoded.as_slice();
    let _instance = ModuleInstanceId::consensus_decode_partial(&mut reader, &decoders)?;
    let raw = Vec::<u8>::consensus_decode_partial(&mut reader, &decoders)?;
    anyhow::ensure!(reader.is_empty(), "the module config has trailing bytes");
    Ok((
        id.parse()?,
        FediSocialClientConfig::consensus_decode_whole(&raw, &decoders)?,
    ))
}

/// Each guardian's API, as its seat's loopback port. The federation's iroh
/// endpoints name each guardian's API by the key the harness derives from that
/// port (`local_iroh_overrides_for_grid`), and `fedimint-cli` has no client
/// for `fedi-social` to call it with.
fn guardian_apis(
    client_config: &serde_json::Value,
    port_base: u16,
    guardian_count: usize,
) -> anyhow::Result<BTreeMap<PeerId, SafeUrl>> {
    let endpoints = client_config["global"]["api_endpoints"]
        .as_object()
        .with_context(|| format!("the client config lists guardians: {client_config}"))?;
    let mut apis = BTreeMap::new();
    for (peer, endpoint) in endpoints {
        let url = endpoint["url"]
            .as_str()
            .with_context(|| format!("guardian {peer} has an API url: {endpoint}"))?;
        let port = (0..u16::try_from(guardian_count)?)
            .map(|guardian| port_base + guardian * MG_PORT_STRIDE + 1)
            .find(|&port| {
                let node_id: NodeId = SecretKey::from_bytes(&e2e_iroh_key(port, b"api")).public();
                url.contains(&node_id.to_string())
            })
            .with_context(|| format!("guardian {peer}'s API {url} is one of this test's seats"))?;
        apis.insert(
            PeerId::from(peer.parse::<u16>()?),
            SafeUrl::parse(&format!("ws://127.0.0.1:{port}"))?,
        );
    }
    anyhow::ensure!(apis.len() == guardian_count, "every guardian has an API");
    Ok(apis)
}

/// Call `method` of the `fedi-social` module on guardian `peer`, as the
/// member's app does.
async fn social_api(
    api: &DynModuleApi,
    peer: usize,
    method: &str,
    params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    api.request_raw(
        PeerId::from(u16::try_from(peer)?),
        method,
        &ApiRequestErased::new(params),
    )
    .await
    .with_context(|| format!("guardian {peer} answers fedi-social {method}"))
}

/// Phone `n`'s Iroh endpoint, its key its own.
async fn phone_endpoint(n: u8) -> anyhow::Result<Endpoint> {
    Endpoint::builder(presets::N0DisableRelay)
        .secret_key(fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[n; 32]))
        .bind()
        .await
        .context("bind a phone endpoint")
}

async fn dial_guardian_link(
    phone: &Endpoint,
    locator: &str,
) -> anyhow::Result<GuardianLinkServiceClient> {
    let locator: Locator = serde_json::from_str(locator)?;
    let connection = phone
        .connect(locator.endpoint_addr, GUARDIAN_LINK_ALPN)
        .await
        .context("dial the guardian link")?;
    Ok(GuardianLinkServiceClient::new(connection))
}

/// Link `phone` to MG `index` the way the operator does: open an offer on the
/// dashboard and scan its URI.
async fn link_phone(
    manifold_guardian_bin: &Path,
    temp: &Path,
    index: usize,
    locator: &str,
    callback_origin: &str,
    phone: &Endpoint,
) -> anyhow::Result<GuardianLinkServiceClient> {
    let data_dir = temp.join(format!("mg-{index}"));
    let status = manifold_guardian_admin(
        manifold_guardian_bin,
        &data_dir,
        &["guardian-link", "offer"],
    )
    .await?;
    let uri = status["offer"]["uri"]
        .as_str()
        .with_context(|| format!("MG {index} opens a link offer: {status}"))?;
    let invite = GuardianLinkInvite::parse(uri)?;
    let parsed: Locator = serde_json::from_str(locator)?;
    anyhow::ensure!(
        invite.iroh_endpoint_id == parsed.endpoint_addr.id.to_string(),
        "MG {index}'s offer names its own endpoint"
    );
    let client = dial_guardian_link(phone, locator).await?;
    client
        .link_device(LinkDeviceRequest {
            version: ProtocolV1,
            secret: invite.secret,
            device_label: format!("Phone {index}"),
            callback: DkgCompletionCallback::new(DkgCompletionCallbackInput {
                callback_url: format!("{callback_origin}hooks/phone-{index}/token"),
                idempotency_key: "unused".to_owned(),
            })?,
        })
        .await
        .map_err(|error| anyhow::anyhow!("MG {index} links the phone: {error:?}"))?;
    let linked =
        manifold_guardian_admin(manifold_guardian_bin, &data_dir, &["guardian-link", "show"])
            .await?;
    anyhow::ensure!(
        linked["link"]["device_label"] == format!("Phone {index}"),
        "MG {index} shows the linked phone: {linked}"
    );
    Ok(client)
}
