//! Operator projection of a durable payout job and its native state.

use crate::payout_ecash::EcashPayoutState;
use crate::payout_job::PayoutJob;
use crate::wallet_drain::OutgoingOperation;

/// Durable job information with the current native operation projection.
#[derive(Clone, Debug)]
pub struct PayoutJobStatus {
    /// Durable request and native-operation identity.
    pub job: PayoutJob,
    /// Current native state, by the job's method.
    pub native: PayoutNativeStatus,
}

/// The native projection of one job. Each variant is `None` only before an
/// operation has committed.
#[derive(Clone, Debug)]
pub enum PayoutNativeStatus {
    Lightning(Option<OutgoingOperation>),
    Ecash(Option<EcashPayoutState>),
}

impl PayoutJobStatus {
    /// The answer about this one payout, with an ecash payout's token.
    pub(crate) fn to_wire_with_token(&self) -> mg_core::payout_wire::PayoutJobStatusWire {
        self.wire(EcashPayoutState::to_wire_with_token)
    }

    /// The payout as a list carries it, which the dashboard polls: never the
    /// token.
    pub(crate) fn to_listed_wire(&self) -> mg_core::payout_wire::PayoutJobStatusWire {
        self.wire(EcashPayoutState::to_listed_wire)
    }

    fn wire(
        &self,
        ecash: fn(&EcashPayoutState) -> mg_core::payout_wire::EcashPayoutStateWire,
    ) -> mg_core::payout_wire::PayoutJobStatusWire {
        use mg_core::payout_wire::PayoutNativeStatusWire;
        mg_core::payout_wire::PayoutJobStatusWire {
            job: self.job.to_wire(),
            native: match &self.native {
                PayoutNativeStatus::Lightning(payout) => PayoutNativeStatusWire::Lightning {
                    payout: payout.as_ref().map(OutgoingOperation::to_wire),
                },
                PayoutNativeStatus::Ecash(state) => PayoutNativeStatusWire::Ecash {
                    ecash: state.as_ref().map(ecash),
                },
            },
        }
    }
}
