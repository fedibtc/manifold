//! The compiled set of consensus-metadata keys this MG will relay.
//!
//! `SetMetaField` is a request to change what a federation says about itself,
//! so the MG does not act as a transparent pipe for it: every key must have
//! a typed [`MetaFieldValidator`] compiled into the `VALIDATORS` registry, and
//! an unrecognized key is refused rather than forwarded
//! ([`ARCH-manifold-guardian-product-boundary`](../../specs/ARCH-manifold-guardian-product-boundary.md), *Complete
//! the declared cross-component surface*). Adding a key here is the decision
//! to serve it; there is no runtime allowlist to widen.
//!
//! The name, icon, welcome, and terms keys use the shared metadata validators.
//! The Fedi app settings are the [`FederationAppSetting`] keys. The directory,
//! privacy-policy keys, formation-owned guardian-fee remittance value, and
//! Fedi-operated keys such as `vetted_gateways` are deliberately absent. The
//! guardian-fee rate and Fedi's minimum fee are the only fee fields served here
//! after formation.

use fedi_decentralized_service_manifold_guardian::{
    FEDERATION_ICON_URL_META_FIELD_KEY, FEDERATION_METADATA_RAW_MAX_BYTES,
    FEDERATION_NAME_META_FIELD_KEY, FEDI_MIN_FEE_META_FIELD_KEY, FederationAppSetting,
    FederationMetadataIconUrl, FederationMetadataName, FederationMetadataTermsUrl,
    FederationMetadataWelcomeMessage, FediMinFee, GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY,
    MAX_FEDI_MIN_FEE_BYTES, MetaFieldKey, MetaFieldValue, TERMS_OF_SERVICE_URL_META_FIELD_KEY,
    WELCOME_MESSAGE_META_FIELD_KEY,
};

/// Bound attacker-controlled keys before either child access or logging.
const META_FIELD_KEY_MAX_BYTES: usize = 128;

/// One consensus-metadata key's compiled validation policy.
///
/// An implementation owns the complete decision for its key: the absolute raw
/// resource bound checked before any child access, and the semantic validation
/// run before a proposal can reach fedimintd.
pub trait MetaFieldValidator {
    /// The exact meta key this validator serves.
    fn key(&self) -> &'static str;

    /// Absolute raw byte cap on the wire value, enforced before child access.
    ///
    /// Validators trim some values for validation, but the exact
    /// original string is what guardians place in the whole consensus object.
    /// The absolute raw cap therefore bounds child work and retry waves
    /// while still allowing ordinary whitespace padding.
    fn raw_value_max_bytes(&self) -> usize;

    /// Validate a proposed value against this key's compiled policy.
    fn validate(&self, value: &str) -> Result<(), MetaFieldError>;
}

/// The complete compiled validator set. Adding an entry here is the decision
/// to serve its key.
const VALIDATORS: &[&dyn MetaFieldValidator] = &[
    &GuardianFeeSendPpmValidator,
    &FediMinFeeValidator,
    &FederationNameValidator,
    &FederationIconUrlValidator,
    &WelcomeMessageValidator,
    &TermsOfServiceUrlValidator,
    &FederationAppSetting::AutojoinCommunities,
    &FederationAppSetting::DefaultGroupChats,
    &FederationAppSetting::PinnedMessage,
    &FederationAppSetting::DefaultCurrency,
    &FederationAppSetting::StabilityPoolDisabled,
    &FederationAppSetting::MultispendDisabled,
    &FederationAppSetting::InviteCodesDisabled,
    &FederationAppSetting::NewMembersDisabled,
    &FederationAppSetting::OfflineWalletDisabled,
    &FederationAppSetting::OnchainDepositsDisabled,
    &FederationAppSetting::MaxBalanceMsats,
    &FederationAppSetting::MaxInvoiceMsats,
    &FederationAppSetting::MaxStableBalanceMsats,
];

fn validator_for(key: &str) -> Option<&'static dyn MetaFieldValidator> {
    VALIDATORS
        .iter()
        .copied()
        .find(|validator| validator.key() == key)
}

/// Why a proposed metadata write was refused before reaching fedimintd.
#[derive(Debug, Eq, PartialEq)]
pub enum MetaFieldError {
    /// The key has no compiled validator, so this MG will not relay it.
    UnknownKey,

    /// The value failed its key's typed validator. The reason is daemon log
    /// material — the wire answers a bare `MetaValueInvalid`.
    InvalidValue(String),
}

/// Validate the wire wrappers through the complete compiled dispatch before
/// probing fedimintd.
pub fn validate_meta_field(
    key: &MetaFieldKey,
    value: &MetaFieldValue,
) -> Result<(), MetaFieldError> {
    if key.0.len() > META_FIELD_KEY_MAX_BYTES {
        return Err(MetaFieldError::UnknownKey);
    }
    let validator = validator_for(&key.0).ok_or(MetaFieldError::UnknownKey)?;
    let max_bytes = validator.raw_value_max_bytes();
    if value.0.len() > max_bytes {
        return invalid(format!(
            "metadata value exceeds its {max_bytes}-byte absolute raw limit"
        ));
    }
    validator.validate(&value.0)
}

fn invalid(reason: impl Into<String>) -> Result<(), MetaFieldError> {
    Err(MetaFieldError::InvalidValue(reason.into()))
}

/// Use the same federation-name validation as the FA client.
struct FederationNameValidator;

impl MetaFieldValidator for FederationNameValidator {
    fn key(&self) -> &'static str {
        FEDERATION_NAME_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        FEDERATION_METADATA_RAW_MAX_BYTES
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FederationMetadataName::try_from(value.to_owned())
            .map(|_| ())
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

/// Use the same welcome-message validation as the FA client.
struct WelcomeMessageValidator;

impl MetaFieldValidator for WelcomeMessageValidator {
    fn key(&self) -> &'static str {
        WELCOME_MESSAGE_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        FEDERATION_METADATA_RAW_MAX_BYTES
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FederationMetadataWelcomeMessage::try_from(value.to_owned())
            .map(|_| ())
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

/// Validate icon URLs with the shared public-host and size checks.
struct FederationIconUrlValidator;

impl MetaFieldValidator for FederationIconUrlValidator {
    fn key(&self) -> &'static str {
        FEDERATION_ICON_URL_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        FEDERATION_METADATA_RAW_MAX_BYTES
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FederationMetadataIconUrl::try_from(value.to_owned())
            .map(|_| ())
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

/// Apply the same terms URL validation as the FA caller.
struct TermsOfServiceUrlValidator;

impl MetaFieldValidator for TermsOfServiceUrlValidator {
    fn key(&self) -> &'static str {
        TERMS_OF_SERVICE_URL_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        FEDERATION_METADATA_RAW_MAX_BYTES
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FederationMetadataTermsUrl::try_from(value.to_owned())
            .map(|_| ())
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

/// Delegate to the shared Fedi app setting rules the FA pre-validates with.
impl MetaFieldValidator for FederationAppSetting {
    fn key(&self) -> &'static str {
        FederationAppSetting::key(*self)
    }

    fn raw_value_max_bytes(&self) -> usize {
        FederationAppSetting::raw_max_bytes(*self)
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FederationAppSetting::validate(*self, value)
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

/// Validate the generic rate-maintenance value. The caller applies its
/// deployment-published floor before child access.
struct GuardianFeeSendPpmValidator;

impl MetaFieldValidator for GuardianFeeSendPpmValidator {
    fn key(&self) -> &'static str {
        GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        6
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        value
            .parse::<u64>()
            .ok()
            .filter(|value| *value <= 210_000)
            .map(|_| ())
            .ok_or_else(|| MetaFieldError::InvalidValue("invalid guardian-fee rate".to_owned()))
    }
}

/// Validate the shape of Fedi's minimum fee. The caller checks the amount and
/// the account against its published minimum and the live recipient list.
struct FediMinFeeValidator;

impl MetaFieldValidator for FediMinFeeValidator {
    fn key(&self) -> &'static str {
        FEDI_MIN_FEE_META_FIELD_KEY
    }

    fn raw_value_max_bytes(&self) -> usize {
        MAX_FEDI_MIN_FEE_BYTES
    }

    fn validate(&self, value: &str) -> Result<(), MetaFieldError> {
        FediMinFee::parse_canonical(value)
            .map(|_| ())
            .map_err(|error| MetaFieldError::InvalidValue(error.to_string()))
    }
}

#[cfg(test)]
#[path = "../tests/meta_fields.rs"]
mod tests;
