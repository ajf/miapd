use crate::types::{DownstreamInterface, PrefixOffset};

/// Errors computing a single downstream /64 from a delegation + offset.
/// Carries no interface context — see [`PlanError`] for the
/// interface-attributed wrapper used by [`crate::planner::PrefixPlanner`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlannerError {
    #[error(
        "offset {offset:?} overflows the delegation (length {delegated_len}, only {available} /64 offsets available)"
    )]
    OffsetOverflow {
        offset: PrefixOffset,
        delegated_len: u8,
        available: u128,
    },
    #[error("delegated prefix length {0} is narrower than a /64 and cannot be split into /64s")]
    DelegationTooNarrow(u8),
}

/// A [`PlannerError`] attributed to the downstream interface it occurred
/// for.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("downstream interface {interface}: {source}")]
pub struct PlanError {
    pub interface: DownstreamInterface,
    #[source]
    pub source: PlannerError,
}

/// Errors constructing or validating a domain value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TypeError {
    #[error("prefix length {0} exceeds 128 bits")]
    PrefixLenOutOfRange(u8),
    #[error("prefix length hint {0} is not a usable delegation size (must be 1..=64)")]
    InvalidPrefixHintLen(u8),
    #[error("interface name must not be empty")]
    EmptyInterfaceName,
    #[error("downstream prefix {0} is not a /64")]
    NotASlash64(ipnet::Ipv6Net),
    #[error("malformed MAC address {0:?} (expected aa:bb:cc:dd:ee:ff)")]
    MalformedMacAddress(String),
}

/// Errors from the [`crate::lease_store::LeaseStore`] trait.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored data is corrupt: {0}")]
    Corrupt(String),
}

/// Errors from the [`crate::eos_control::EosControl`] trait.
#[derive(Debug, thiserror::Error)]
pub enum EosError {
    #[error("EOS SDK error: {0}")]
    Sdk(String),
    #[error("eAPI error: {0}")]
    Eapi(String),
    #[error("interface {0} is not configured for miapd")]
    UnconfiguredInterface(crate::types::InterfaceName),
}
