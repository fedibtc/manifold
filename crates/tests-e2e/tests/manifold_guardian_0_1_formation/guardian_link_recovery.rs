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
    GUARDIAN_LINK_ALPN, GUARDIAN_LINK_MAX_RESPONSE_BYTES, GetSocialRecoveryVideoRequest,
    GuardianLinkError, GuardianLinkInvite, GuardianLinkService as _, GuardianLinkServiceClient,
    LinkDeviceRequest, LinkDeviceWithoutHookRequest, SocialRecoveryId,
};
use fedi_iroh_rpc::RpcClient;
use fedi_social_server::common::KIND as FEDI_SOCIAL_KIND;
use fedi_social_server::common::common::{
    BackupId, BackupRequest, DoubleEncryptedData, EncryptedRecoveryShare, RecoveryId,
    RecoveryRequest, SerdeEncodable, VerificationDocument,
};
use fedi_social_server::common::config::FediSocialClientConfig;
use fedimint_api_client::api::DynGlobalApi;
use fedimint_connectors::ConnectorRegistry;
use fedimint_core::PeerId;
use fedimint_core::core::ModuleInstanceId;
use fedimint_core::encoding::Decodable as _;
use fedimint_core::module::ApiRequestErased;
use fedimint_core::module::registry::ModuleDecoderRegistry;
use fedimint_core::secp256k1::{Keypair, SECP256K1};
use fedimint_core::util::SafeUrl;

use super::*;

/// The file of calls the member's app makes, and of its answers.
pub(super) const MEMBER_APP_CALLS_ENV: &str = "MG_E2E_MEMBER_APP_CALLS";
pub(super) const MEMBER_APP_ANSWERS_ENV: &str = "MG_E2E_MEMBER_APP_ANSWERS";

/// A phone's recording, far above the 100 kB a guardian's Iroh API accepted
/// per request before Fedimint v0.13.1-fedi3.3.
const VIDEO_BYTES: u32 = 1024 * 1024;

/// The number of the phone another replaces.
const REPLACED_PHONE: u8 = u8::MAX - 1;

/// What the member backed up and gets back.
const SEED_PHRASE: &str = "member seed phrase recovered through linked guardians";

/// Back up and recover a member of the federation `member` joined, approving
/// through phones linked to the first MGs at `locators`, as many as the
/// module's threshold needs. Every MG runs with a push gateway at
/// `callback_origin`, which the hook of an older app's link must sit under.
pub(super) async fn recover_member_through_linked_guardians(
    manifold_guardian_bin: &Path,
    temp: &Path,
    locators: &[String],
    callback_origin: &str,
    member: &FedimintCli<'_>,
) -> anyhow::Result<()> {
    let client_config = member
        .run_json(&["dev", "config"], Duration::from_secs(30))
        .await?;
    let (module_id, config) = fedi_social_module(&client_config)?;
    let app = MemberApp {
        temp,
        iroh_overrides: member.iroh_overrides,
        guardians: client_config["global"]["api_endpoints"].clone(),
        module_id,
    };
    let pk_set = &config.federation_pk_set;
    let needed = pk_set.threshold() + 1;
    anyhow::ensure!(
        needed < locators.len(),
        "some guardian approves nothing: {needed} of {} needed",
        locators.len()
    );

    // The member backs up their seed and their video, then starts a recovery
    // from their recovery file's key with a fresh session key.
    let video: Vec<u8> = (0..VIDEO_BYTES).map(|i| (i % 251) as u8).collect();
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
    let backup = serde_json::to_value(&backup)?;
    let recovery = serde_json::to_value(&recovery)?;
    app.call(
        (0..locators.len())
            .map(|peer| (peer, "backup", backup.clone()))
            .chain((0..locators.len()).map(|peer| (peer, "recover", recovery.clone())))
            .collect(),
    )
    .await?;
    let wire_id: SocialRecoveryId = recovery_id.0.to_string().parse()?;

    for (index, locator) in locators.iter().enumerate().take(needed) {
        // MG 0's phone replaces one an older app linked with a push hook, MG 1
        // keeps such a phone, and the others link a current app's phone.
        let replaced = if index == 0 {
            let phone = phone_endpoint(REPLACED_PHONE).await?;
            let client = link_phone(
                manifold_guardian_bin,
                temp,
                index,
                locator,
                Some(callback_origin),
                &phone,
            )
            .await?;
            Some((phone, client))
        } else {
            None
        };
        let phone = phone_endpoint(u8::try_from(index)?).await?;
        let client = link_phone(
            manifold_guardian_bin,
            temp,
            index,
            locator,
            (index == 1).then_some(callback_origin),
            &phone,
        )
        .await?;
        if let Some((old_phone, old_client)) = replaced {
            // The key of the replaced phone neither reads nor approves, on
            // its open connection or on a new one.
            for client in [old_client, dial_guardian_link(&old_phone, locator).await?] {
                let video = client
                    .get_social_recovery_video(GetSocialRecoveryVideoRequest {
                        version: ProtocolV1,
                        recovery_id: wire_id,
                    })
                    .await;
                anyhow::ensure!(
                    video.as_ref().err() == Some(&GuardianLinkError::NotLinked),
                    "MG {index} refuses the video to the replaced phone: {:?}",
                    video.map(|response| response.video.len())
                );
                let approved = client
                    .approve_social_recovery(ApproveSocialRecoveryRequest {
                        version: ProtocolV1,
                        recovery_id: wire_id,
                    })
                    .await;
                anyhow::ensure!(
                    approved.as_ref().err() == Some(&GuardianLinkError::NotLinked),
                    "MG {index} refuses the replaced phone's approval: {approved:?}"
                );
            }
            old_phone.close().await;
        }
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
    let answers = app
        .call(
            (0..locators.len())
                .map(|peer| Ok((peer, "decryption_share", serde_json::to_value(recovery_id)?)))
                .collect::<anyhow::Result<_>>()?,
        )
        .await?;
    let mut shares = Vec::new();
    for (peer, answer) in answers.into_iter().enumerate() {
        let share: Option<EncryptedRecoveryShare> = serde_json::from_value(answer)?;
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

/// The member's app: calls to the `fedi-social` module of each guardian over
/// the guardian's Iroh API, as a phone makes them. `fedimint-cli` has no client
/// for `fedi-social` to call it with, and this process cannot take the
/// harness's Iroh address overrides, which Fedimint reads from the
/// environment, so a child process makes the calls ([`member_app_child`]).
struct MemberApp<'a> {
    temp: &'a Path,
    iroh_overrides: &'a str,
    /// The client config's `api_endpoints`.
    guardians: serde_json::Value,
    module_id: ModuleInstanceId,
}

impl MemberApp<'_> {
    /// Make each `(peer, method, params)` call in turn; returns the answers.
    async fn call(
        &self,
        calls: Vec<(usize, &str, serde_json::Value)>,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        let request = self.temp.join("member-app-calls.json");
        let answers = self.temp.join("member-app-answers.json");
        std::fs::write(
            &request,
            serde_json::to_vec(&serde_json::json!({
                "guardians": self.guardians,
                "module_id": self.module_id,
                "calls": calls
                    .iter()
                    .map(|(peer, method, params)| serde_json::json!({
                        "peer": peer,
                        "method": method,
                        "params": params,
                    }))
                    .collect::<Vec<_>>(),
            }))?,
        )?;
        let mut child = Command::new(env::current_exe()?);
        child
            .args(["--exact", "member_app_child", "--ignored", "--nocapture"])
            .env("FM_IROH_CONNECT_OVERRIDES_PLAIN", self.iroh_overrides)
            .env("FM_IN_DEVIMINT", "1")
            .env(MEMBER_APP_CALLS_ENV, &request)
            .env(MEMBER_APP_ANSWERS_ENV, &answers)
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(120), child.output())
            .await
            .context("the member's app timed out")??;
        anyhow::ensure!(
            output.status.success(),
            "the member's app failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&std::fs::read(&answers)?)?)
    }
}

/// The calls the member's app makes, read from [`MEMBER_APP_CALLS_ENV`]; its
/// answers go to [`MEMBER_APP_ANSWERS_ENV`].
pub(super) async fn member_app_calls() -> anyhow::Result<()> {
    let request: serde_json::Value = serde_json::from_slice(&std::fs::read(
        env::var_os(MEMBER_APP_CALLS_ENV).context("the parent names the calls")?,
    )?)?;
    let guardians = request["guardians"]
        .as_object()
        .context("the calls name the guardians")?
        .iter()
        .map(|(peer, endpoint)| {
            Ok((
                PeerId::from(peer.parse::<u16>()?),
                SafeUrl::parse(
                    endpoint["url"]
                        .as_str()
                        .context("a guardian has an API url")?,
                )?,
            ))
        })
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
    let module_id: ModuleInstanceId = serde_json::from_value(request["module_id"].clone())?;
    let api = DynGlobalApi::new(
        ConnectorRegistry::build_from_client_defaults()
            .with_env_var_overrides()
            .bind()
            .await,
        guardians,
        None,
    )
    .with_module(module_id);
    let mut answers = Vec::new();
    for call in request["calls"]
        .as_array()
        .context("the request lists calls")?
    {
        let peer = PeerId::from(u16::try_from(
            call["peer"].as_u64().context("a call names its guardian")?,
        )?);
        let method = call["method"].as_str().context("a call names its method")?;
        answers.push(
            api.request_raw(peer, method, &ApiRequestErased::new(call["params"].clone()))
                .await
                .map_err(|error| {
                    anyhow::anyhow!("guardian {peer} fedi-social {method}: {error}")
                })?,
        );
    }
    std::fs::write(
        env::var_os(MEMBER_APP_ANSWERS_ENV).context("the parent names the answers file")?,
        serde_json::to_vec(&answers)?,
    )?;
    Ok(())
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
    // The app's limits: a small request, and a response that fits a video.
    Ok(GuardianLinkServiceClient::from_rpc_client(
        RpcClient::with_limits(connection, 64 * 1024, GUARDIAN_LINK_MAX_RESPONSE_BYTES),
    ))
}

/// Link `phone` to MG `index` the way the operator does: open an offer on the
/// dashboard and scan its URI. A current app names no hook; one that predates
/// asking names a hook at `callback_origin`.
async fn link_phone(
    manifold_guardian_bin: &Path,
    temp: &Path,
    index: usize,
    locator: &str,
    callback_origin: Option<&str>,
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
    let device_label = format!("Phone {index}");
    match callback_origin {
        Some(origin) => client
            .link_device(LinkDeviceRequest {
                version: ProtocolV1,
                secret: invite.secret,
                device_label,
                callback: DkgCompletionCallback::new(DkgCompletionCallbackInput {
                    callback_url: format!("{origin}hooks/phone-{index}/token"),
                    idempotency_key: "unused".to_owned(),
                })?,
            })
            .await
            .map(drop),
        None => client
            .link_device_without_hook(LinkDeviceWithoutHookRequest {
                version: ProtocolV1,
                secret: invite.secret,
                device_label,
            })
            .await
            .map(drop),
    }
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
