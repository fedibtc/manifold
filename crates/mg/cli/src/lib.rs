//! Operator CLI for a running Manifold Guardian daemon.

use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use fedi_decentralized_service_manifold_guardian::{FederationId, MonthlyDataBudget, SeatId};
use mg_core::admin::{self, AdminError, AdminErrorKind, AdminRequest};
use tracing_subscriber::prelude::*;

#[derive(Debug, Subcommand)]
pub enum AdminVerb {
    /// Show or replace the offered plans.
    Plans {
        #[command(subcommand)]
        verb: PlansVerb,
    },
    /// Show or replace the durable seat-admission ceiling.
    Capacity {
        #[command(subcommand)]
        verb: CapacityVerb,
    },
    /// Manage setup-payment federation wallets.
    PaymentFederations {
        #[command(subcommand)]
        verb: PaymentFederationsVerb,
    },
    /// Configure the one Lightning destination used by revenue sweeps, and
    /// read, confirm, or cancel payout requests.
    Payout {
        #[command(subcommand)]
        verb: PayoutVerb,
    },
    /// Inspect seats.
    Seats {
        #[command(subcommand)]
        verb: SeatsVerb,
    },
    /// Guardian-fee revenue from the federations this fleet guards.
    GuardianFees {
        #[command(subcommand)]
        verb: GuardianFeesVerb,
    },
    /// Guardian codes (SeatGrants): each gives one free seat on this MG to
    /// whichever FA redeems it.
    GuardianCodes {
        #[command(subcommand)]
        verb: GuardianCodesVerb,
    },
    /// The phone linked to this host, which gets a push notification when
    /// its guardians need attention.
    GuardianLink {
        #[command(subcommand)]
        verb: GuardianLinkVerb,
    },
    /// Identity material for operator onboarding (registry listing, holder
    /// authorization).
    Onboarding,
    /// Fetch and durably retain Holder authorizations published for this MG.
    RefreshHolderAuthorizations,
    /// Rotate the MG-wide telemetry capability and register it immediately.
    ReenrollTelemetry,
    /// Print the root mnemonic phrase (stdout only; treat it like the
    /// fleet's master key). A full backup also needs a stopped copy of the
    /// complete data root because post-DKG guardian shares are not derived.
    /// Before starting a whole-data-root restore, remove `safe-events/` and
    /// every `seats/*/safe-events/` directory so restored cursor coordinates
    /// receive new incarnations.
    ShowMnemonic,
    /// Set this host up. A daemon started on an empty data root waits here
    /// until one of these runs (SPEC-nostr-backup-restore).
    Onboard {
        #[command(subcommand)]
        verb: OnboardVerb,
    },
}

#[derive(Debug, Subcommand)]
pub enum OnboardVerb {
    /// Become a Manifold Guardian that has never existed before: generate the root
    /// mnemonic and start with no seats.
    New {
        /// Succeed instead of refusing when this host is already onboarded.
        /// For orchestrators whose want is "ensure onboarded"; an operator
        /// setting a host up should leave it off and see the refusal.
        #[arg(long)]
        if_needed: bool,
    },
    /// Become the recovery of a Manifold Guardian that did exist, from its root
    /// mnemonic. Its seats are rebuilt from the encrypted documents that
    /// phrase can find and read.
    Restore {
        /// File holding the phrase and nothing else. Read once, never written
        /// back: the phrase's home from then on is this install's database.
        #[arg(long)]
        mnemonic_file: PathBuf,
        /// Acknowledge that the guardians being restored are permanently
        /// offline. Two hosts running one guardian identity equivocate, and
        /// mnemonic-only recovery makes standing up a second copy easy. No
        /// state the daemon can observe answers this, so the operator asserts
        /// it.
        #[arg(long)]
        acknowledge_original_host_is_gone: bool,
    },
    /// Run this host without a badge: leave the Holder-authorization stage
    /// without one. It publishes no advertisement until
    /// `refresh-holder-authorizations` enrolls an authorization.
    SkipHolderAuthorization,
    /// Finish setup once Holder authorization is observed or skipped.
    Offer {
        #[arg(long)]
        max_seats: MaxSeatsArg,
        #[arg(long = "price-msats")]
        price_msats: Option<u64>,
        /// Whether this host's internet has a monthly data cap: `unlimited`,
        /// or the GB this guardian may use a month.
        #[arg(long = "monthly-data")]
        monthly_data: DataBudgetArg,
    },
}

#[derive(Debug, Subcommand)]
pub enum CapacityVerb {
    Show,
    Set {
        max_seats: MaxSeatsArg,
    },
    /// Sell no more seats than this monthly data budget in GB covers, at the
    /// data per seat Fedi publishes, or `unlimited` for an internet plan with
    /// no monthly data cap. Running seats keep running.
    SetDataBudget {
        monthly_data: DataBudgetArg,
    },
}

/// An operator's monthly data answer: a whole number of GB, or `unlimited`.
#[derive(Clone, Copy, Debug)]
pub struct DataBudgetArg(MonthlyDataBudget);

impl std::str::FromStr for DataBudgetArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.parse() {
            Ok(MonthlyDataBudget::NotSet) | Err(_) => {
                Err("expected a whole number of GB above 0, or `unlimited`".to_owned())
            }
            Ok(budget) => Ok(Self(budget)),
        }
    }
}

/// An operator seat limit: a whole number, or `automatic` for no operator cap.
#[derive(Clone, Copy, Debug)]
pub struct MaxSeatsArg(Option<u32>);

impl std::str::FromStr for MaxSeatsArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "automatic" {
            return Ok(Self(None));
        }
        value
            .parse()
            .map(|max_seats| Self(Some(max_seats)))
            .map_err(|_| "expected a whole number or `automatic`".to_owned())
    }
}

#[derive(Debug, Subcommand)]
pub enum PlansVerb {
    Show,
    /// Replace the offer with the given plans. With no `--price`, the fleet
    /// offers nothing.
    Set {
        /// Offer paid InfiniteBestEffort at this price, in millisatoshis.
        #[arg(long = "price-msats")]
        price_msats: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PaymentFederationsVerb {
    /// List payment federations with wallet health and balance: the
    /// accepted common set plus wallet-only leftovers of removed members.
    List,
    /// Sweep the wallet to the configured destination, or with `--method
    /// ecash` pay its whole balance out as one ecash token that `payout
    /// status` prints. The token is a bearer secret.
    Sweep {
        federation_id: String,
        /// Caller-generated idempotency identity for this payout.
        #[arg(long)]
        request_id: mg_core::wallet::PayoutRequestId,
        /// `lightning` or `ecash`.
        #[arg(long, default_value = "lightning")]
        method: mg_core::wallet::PayoutRail,
    },
}

#[derive(Debug, Subcommand)]
pub enum PayoutVerb {
    Show,
    /// Replace the destination, or clear it when omitted.
    Set {
        destination: Option<String>,
    },
    /// Read a durable payout job without starting another payout.
    Status {
        request_id: mg_core::wallet::PayoutRequestId,
    },
    /// Await the exact native operation committed for a durable payout job.
    Await {
        request_id: mg_core::wallet::PayoutRequestId,
    },
    /// List the 20 newest payouts of both methods, newest first, plus every
    /// older ecash payout still in progress. Tokens are left out; `status`
    /// prints one.
    List,
    /// Mark an issued ecash payout redeemed.
    EcashConfirm {
        request_id: mg_core::wallet::PayoutRequestId,
    },
    /// Take an issued ecash payout back into the wallet it left.
    EcashCancel {
        request_id: mg_core::wallet::PayoutRequestId,
    },
}

#[derive(Debug, Subcommand)]
pub enum SeatsVerb {
    List,
    Status {
        seat_id: SeatId,
    },
    /// Stop the seat's fedimintd and free its capacity (terminal).
    Decommission {
        seat_id: SeatId,
    },
}

#[derive(Debug, Subcommand)]
pub enum GuardianCodesVerb {
    /// Every code this MG issued, with its state; an unused code's
    /// `manifold:seat-grant` URI is printed again.
    List,
    /// Issue a code and print its `manifold:seat-grant` URI to share.
    Create {
        /// Your own note on who the code is for, at most 32 characters. The
        /// FA that redeems the code sees it.
        #[arg(long)]
        label: Option<String>,
    },
    /// Revoke an unused code, so it is refused.
    Revoke {
        grant_nonce: fedi_decentralized_service_manifold_guardian::SeatGrantNonce,
    },
}

#[derive(Debug, Subcommand)]
pub enum GuardianLinkVerb {
    /// The linked phone, the open link offer, and whether this host can
    /// notify a phone at all.
    Show,
    /// Open a ten-minute link offer and print the `manifold:guardian-link` URI
    /// to scan. The URI carries a one-time secret.
    Offer,
    /// Forget the linked phone and close any open offer.
    Revoke,
    /// Send the linked phone a test notification now.
    Test,
}

#[derive(Debug, Subcommand)]
pub enum GuardianFeesVerb {
    /// The remittance account, balances, and recent remittances for one
    /// seat's federation.
    Show {
        #[command(flatten)]
        seat_id: GuardianFeeSeatIdArgs,
        /// How many recent remittances to report.
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Move everything remitted so far out of the pool. Locked deposits leave
    /// at the next cycle turnover, so re-check `show` afterwards.
    Collect {
        #[command(flatten)]
        seat_id: GuardianFeeSeatIdArgs,
    },
    /// Sweep collected ecash to the configured destination, or with
    /// `--method ecash` pay it all out as one ecash token that `payout
    /// status` prints. The token is a bearer secret.
    Sweep {
        #[command(flatten)]
        seat_id: GuardianFeeSeatIdArgs,
        /// Caller-generated idempotency identity for this payout.
        #[arg(long)]
        request_id: mg_core::wallet::PayoutRequestId,
        /// `lightning` or `ecash`.
        #[arg(long, default_value = "lightning")]
        method: mg_core::wallet::PayoutRail,
    },
}

/// One required seat-id input, in either the established positional form or
/// the compatibility option form.
#[derive(Debug, ClapArgs)]
#[group(required = true, multiple = false)]
pub struct GuardianFeeSeatIdArgs {
    /// Seat id, supplied positionally.
    #[arg(value_name = "SEAT_ID")]
    seat_id: Option<SeatId>,
    /// Compatibility spelling for the seat id.
    #[arg(long = "seat-id", value_name = "SEAT_ID")]
    seat_id_option: Option<SeatId>,
}

impl GuardianFeeSeatIdArgs {
    /// Returns the one seat id required by the generated Clap argument group.
    fn into_seat_id(self) -> SeatId {
        self.seat_id
            .or(self.seat_id_option)
            .expect("Clap requires exactly one guardian-fee seat ID")
    }
}

/// Initialize ordinary human-facing logs for a one-shot Admin CLI process.
fn init_admin_logging() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(filter);
    tracing_subscriber::registry().with(stderr).try_init()?;
    Ok(())
}

pub async fn run(data_dir: &Path, verb: AdminVerb) -> anyhow::Result<()> {
    init_admin_logging()?;
    let request = match verb {
        AdminVerb::Plans {
            verb: PlansVerb::Show,
        } => AdminRequest::ShowPlans,
        AdminVerb::Plans {
            verb: PlansVerb::Set { price_msats },
        } => AdminRequest::SetPrice { price_msats },
        AdminVerb::Capacity {
            verb: CapacityVerb::Show,
        } => AdminRequest::ShowCapacity,
        AdminVerb::Capacity {
            verb: CapacityVerb::Set { max_seats },
        } => AdminRequest::SetCapacity {
            max_seats: max_seats.0,
        },
        AdminVerb::Capacity {
            verb: CapacityVerb::SetDataBudget { monthly_data },
        } => AdminRequest::SetDataBudget {
            monthly_data_budget: monthly_data.0,
        },
        AdminVerb::PaymentFederations {
            verb: PaymentFederationsVerb::List,
        } => AdminRequest::ListPaymentFederations,
        AdminVerb::PaymentFederations {
            verb:
                PaymentFederationsVerb::Sweep {
                    federation_id,
                    request_id,
                    method,
                },
        } => AdminRequest::SweepPaymentFees {
            federation_id: FederationId(federation_id),
            request_id,
            method,
        },
        AdminVerb::Payout {
            verb: PayoutVerb::Show,
        } => AdminRequest::PayoutDestination,
        AdminVerb::Payout {
            verb: PayoutVerb::Set { destination },
        } => AdminRequest::SetPayoutDestination { destination },
        AdminVerb::Payout {
            verb: PayoutVerb::Status { request_id },
        } => AdminRequest::PayoutStatus { request_id },
        AdminVerb::Payout {
            verb: PayoutVerb::Await { request_id },
        } => AdminRequest::AwaitPayout { request_id },
        AdminVerb::Payout {
            verb: PayoutVerb::List,
        } => AdminRequest::ListPayouts,
        AdminVerb::Payout {
            verb: PayoutVerb::EcashConfirm { request_id },
        } => AdminRequest::ConfirmEcashPayout { request_id },
        AdminVerb::Payout {
            verb: PayoutVerb::EcashCancel { request_id },
        } => AdminRequest::CancelEcashPayout { request_id },
        AdminVerb::Seats {
            verb: SeatsVerb::List,
        } => AdminRequest::ListSeats,
        AdminVerb::Seats {
            verb: SeatsVerb::Status { seat_id },
        } => AdminRequest::SeatStatus { seat_id },
        AdminVerb::Seats {
            verb: SeatsVerb::Decommission { seat_id },
        } => AdminRequest::DecommissionSeat { seat_id },
        AdminVerb::GuardianFees {
            verb: GuardianFeesVerb::Show { seat_id, limit },
        } => AdminRequest::GuardianFees {
            seat_id: seat_id.into_seat_id(),
            limit,
        },
        AdminVerb::GuardianFees {
            verb: GuardianFeesVerb::Collect { seat_id },
        } => AdminRequest::CollectGuardianFees {
            seat_id: seat_id.into_seat_id(),
        },
        AdminVerb::GuardianFees {
            verb:
                GuardianFeesVerb::Sweep {
                    seat_id,
                    request_id,
                    method,
                },
        } => AdminRequest::SweepGuardianFees {
            seat_id: seat_id.into_seat_id(),
            request_id,
            method,
        },
        AdminVerb::GuardianCodes {
            verb: GuardianCodesVerb::List,
        } => AdminRequest::ListSeatGrants,
        AdminVerb::GuardianCodes {
            verb: GuardianCodesVerb::Create { label },
        } => AdminRequest::CreateSeatGrant { label },
        AdminVerb::GuardianCodes {
            verb: GuardianCodesVerb::Revoke { grant_nonce },
        } => AdminRequest::RevokeSeatGrant { grant_nonce },
        AdminVerb::GuardianLink {
            verb: GuardianLinkVerb::Show,
        } => AdminRequest::GuardianLink,
        AdminVerb::GuardianLink {
            verb: GuardianLinkVerb::Offer,
        } => AdminRequest::CreateGuardianLinkOffer,
        AdminVerb::GuardianLink {
            verb: GuardianLinkVerb::Revoke,
        } => AdminRequest::RevokeGuardianLink,
        AdminVerb::GuardianLink {
            verb: GuardianLinkVerb::Test,
        } => AdminRequest::TestGuardianLinkNotification,
        AdminVerb::Onboarding => AdminRequest::Onboarding,
        AdminVerb::RefreshHolderAuthorizations => AdminRequest::RefreshHolderAuthorizations,
        AdminVerb::ReenrollTelemetry => AdminRequest::ReenrollTelemetry,
        AdminVerb::ShowMnemonic => AdminRequest::ShowMnemonic,
        AdminVerb::Onboard {
            verb: OnboardVerb::New { if_needed },
        } => AdminRequest::OnboardAsNew { if_needed },
        AdminVerb::Onboard {
            verb:
                OnboardVerb::Restore {
                    mnemonic_file,
                    acknowledge_original_host_is_gone,
                },
        } => AdminRequest::OnboardFromBackup {
            // Read here rather than daemon-side: the phrase is the operator's,
            // and the socket is already the channel `ShowMnemonic` returns one
            // over.
            mnemonic: tokio::fs::read_to_string(&mnemonic_file)
                .await
                .map_err(|err| anyhow::anyhow!("read the mnemonic file: {err}"))?,
            acknowledge_original_host_is_gone,
        },
        AdminVerb::Onboard {
            verb: OnboardVerb::SkipHolderAuthorization,
        } => AdminRequest::SkipHolderAuthorization,
        AdminVerb::Onboard {
            verb:
                OnboardVerb::Offer {
                    max_seats,
                    price_msats,
                    monthly_data,
                },
        } => AdminRequest::ConfigureInitialOffer {
            max_seats: max_seats.0,
            price_msats,
            monthly_data_budget: monthly_data.0,
        },
    };

    let socket = admin::socket_path(data_dir);
    if sends_ecash(&request) {
        ensure_ecash_payouts(admin::request(&socket, &AdminRequest::ListPayouts).await?)?;
    }
    match admin::request(&socket, &request).await? {
        Ok(value) => {
            println!("{}", serde_json::to_string_pretty(&value)?);
            if let Some(warning) = data_budget_warning(&value) {
                eprintln!("warning: {warning}");
            }
            if let Some(incomplete) = value.get("incomplete") {
                tracing::warn!(
                    claimed_msat = value["claimed_msat"].as_u64().unwrap_or_default(),
                    phase = incomplete["phase"].as_str().unwrap_or("unknown"),
                    error = incomplete["error"]
                        .as_str()
                        .unwrap_or("refresh status before retrying"),
                    "guardian-fee collection incomplete",
                );
            }
            Ok(())
        }
        // The operator reads the sentence; the discriminant beside it is for
        // the browser wizard, which has to pick a recovery action.
        Err(error) => {
            eprintln!("error: {}", error.message);
            std::process::exit(1);
        }
    }
}

/// Whether the request starts an ecash payout.
fn sends_ecash(request: &AdminRequest) -> bool {
    matches!(
        request,
        AdminRequest::SweepPaymentFees {
            method: mg_core::wallet::PayoutRail::Ecash,
            ..
        } | AdminRequest::SweepGuardianFees {
            method: mg_core::wallet::PayoutRail::Ecash,
            ..
        }
    )
}

/// Refuse an ecash payout when the daemon predates ecash payouts. Such a
/// daemon ignores the `method` it does not know and would pay over Lightning
/// instead, so the CLI first asks for `ListPayouts`, which came with ecash
/// payouts: a daemon that cannot parse it cannot pay ecash either. This
/// happens when the CLI is newer than the running daemon, such as after an
/// upgrade before the daemon restarts.
fn ensure_ecash_payouts(probe: Result<serde_json::Value, AdminError>) -> anyhow::Result<()> {
    match probe {
        Err(AdminError {
            kind: AdminErrorKind::UnparsableRequest,
            ..
        }) => anyhow::bail!(
            "the running daemon predates ecash payouts and would pay over Lightning instead; \
             restart it on this release first"
        ),
        Ok(_) | Err(_) => Ok(()),
    }
}

/// What to tell an operator whose monthly data budget covers no seat, from a
/// capacity response. The budget stands: it is the operator's answer, and
/// the MG only stops selling.
fn data_budget_warning(capacity: &serde_json::Value) -> Option<String> {
    if capacity.get("data_max_seats")?.as_u64()? != 0 {
        return None;
    }
    let budget = capacity.get("monthly_data_budget")?.as_str()?;
    let per_seat = capacity.get("seat_monthly_data_gb")?.as_u64()?;
    Some(format!(
        "{budget} GB is less than one seat (about {per_seat} GB a month). \
         This guardian will not sell new seats."
    ))
}

#[cfg(test)]
mod tests;
