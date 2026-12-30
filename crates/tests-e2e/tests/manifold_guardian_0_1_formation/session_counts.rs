//! Each guardian's session count, read from all of them at the same time.
//!
//! A `fedimint-cli` process per guardian would do too, but it locks its client
//! database, so the calls would have to run one after the other.

use std::collections::BTreeMap;

use fedimint_api_client::api::DynGlobalApi;
use fedimint_connectors::ConnectorRegistry;
use fedimint_core::PeerId;
use fedimint_core::endpoint_constants::SESSION_COUNT_ENDPOINT;
use fedimint_core::module::ApiRequestErased;
use fedimint_core::util::SafeUrl;

use super::*;

/// The files with the guardians that the child process asks, and with their
/// answers.
const GUARDIANS_ENV: &str = "MG_E2E_SESSION_COUNT_GUARDIANS";
const COUNTS_ENV: &str = "MG_E2E_SESSION_COUNTS";
/// Enough for the child's start and one [`FEDIMINT_CLI_META_TIMEOUT`].
const CHILD_TIMEOUT: Duration = Duration::from_secs(60);

/// The session count of each guardian of the federation that `client` joined,
/// or None if it does not answer.
///
/// Every call opens new connections over the guardians' Iroh APIs, as a client
/// that starts does. A child process makes them ([`session_counts_child`]):
/// Fedimint reads the harness's Iroh address overrides from the environment.
pub(super) async fn session_counts(
    client: &FedimintCli<'_>,
    guardian_count: usize,
) -> Vec<Option<u64>> {
    ask_guardians(client, guardian_count)
        .await
        .unwrap_or_else(|error| {
            eprintln!("no session counts read: {error:#}");
            vec![None; guardian_count]
        })
}

async fn ask_guardians(
    client: &FedimintCli<'_>,
    guardian_count: usize,
) -> anyhow::Result<Vec<Option<u64>>> {
    let guardians = client.data_dir.with_extension("guardians.json");
    if !guardians.exists() {
        let config = client
            .run_json(&["dev", "config"], FEDIMINT_CLI_CALL_TIMEOUT)
            .await?;
        let urls = (0..guardian_count)
            .map(|peer| {
                config["global"]["api_endpoints"][peer.to_string()]["url"]
                    .as_str()
                    .map(ToOwned::to_owned)
                    .with_context(|| format!("guardian {peer} has an API url"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        std::fs::write(&guardians, serde_json::to_vec(&urls)?)?;
    }
    let counts = client.data_dir.with_extension("session-counts.json");
    let mut child = Command::new(env::current_exe()?);
    child
        .args([
            "--exact",
            "session_counts::session_counts_child",
            "--ignored",
        ])
        .env("FM_IROH_CONNECT_OVERRIDES_PLAIN", client.iroh_overrides)
        .env("FM_IN_DEVIMINT", "1")
        .env(GUARDIANS_ENV, &guardians)
        .env(COUNTS_ENV, &counts);
    run_expect_success(child, "session counts", CHILD_TIMEOUT).await?;
    let counts: Vec<Option<u64>> = serde_json::from_slice(&std::fs::read(&counts)?)?;
    anyhow::ensure!(
        counts.len() == guardian_count,
        "{} session counts of {guardian_count} guardians",
        counts.len()
    );
    Ok(counts)
}

/// Whether every guardian that answered is in the same session.
pub(super) fn in_same_session(counts: &[Option<u64>]) -> bool {
    let max = counts.iter().flatten().max().copied().unwrap_or_default();
    let min = counts.iter().flatten().min().copied().unwrap_or_default();
    min > 0 && min + 1 >= max
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawned by the formation tests with the harness's Iroh overrides"]
async fn session_counts_child() {
    read_session_counts()
        .await
        .expect("read the guardians' session counts");
}

async fn read_session_counts() -> anyhow::Result<()> {
    let urls: Vec<SafeUrl> = serde_json::from_slice(&std::fs::read(
        env::var_os(GUARDIANS_ENV).context("the parent names the guardians")?,
    )?)?;
    let guardians: BTreeMap<PeerId, SafeUrl> = (0_u16..).map(PeerId::from).zip(urls).collect();
    let api = DynGlobalApi::new(
        ConnectorRegistry::build_from_client_defaults()
            .with_env_var_overrides()
            .bind()
            .await,
        guardians.clone(),
        None,
    );
    let request = ApiRequestErased::default();
    let counts = join_all(guardians.keys().map(|peer| async {
        let answer = tokio::time::timeout(
            FEDIMINT_CLI_META_TIMEOUT,
            api.request_raw(*peer, SESSION_COUNT_ENDPOINT, &request),
        )
        .await;
        match answer {
            Ok(Ok(count)) => Some(count.as_u64().unwrap_or_default()),
            Ok(Err(_)) | Err(_) => None,
        }
    }))
    .await;
    std::fs::write(
        env::var_os(COUNTS_ENV).context("the parent names the answers file")?,
        serde_json::to_vec(&counts)?,
    )?;
    Ok(())
}
