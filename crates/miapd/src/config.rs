//! Daemon configuration read from EOS `daemon` agent-options (design
//! brief §12).

use miapd_core::config::{ConfigError as DownstreamConfigError, DownstreamConfig};
use miapd_core::eos_control::EosControl;
use miapd_core::error::EosError;
use miapd_core::types::{InterfaceName, PrefixHintLen, UpstreamInterface};
use std::time::Duration;
use thiserror::Error;

/// How long a deprecated prefix may linger before withdrawal — a cap on
/// the drain interval described in design brief §9 step 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxDrainSeconds(u32);

impl MaxDrainSeconds {
    pub fn new(secs: u32) -> Self {
        Self(secs)
    }

    pub fn as_duration(self) -> Duration {
        Duration::from_secs(self.0 as u64)
    }
}

impl Default for MaxDrainSeconds {
    /// One hour: long enough for RFC 4862 deprecation to be noticed by
    /// hosts, short enough that a stuck migration doesn't linger for
    /// days.
    fn default() -> Self {
        Self(3600)
    }
}

/// The closed set of `daemon miapd` agent-option keys (design brief §12)
/// — an enum rather than string literals, per §13's "closed sets are
/// enums, never strings matched at runtime".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKey {
    UpstreamInterface,
    PrefixHintLength,
    Downstream,
    MaxDrainSeconds,
    RapidCommit,
}

impl OptionKey {
    /// Every key, for the off-switch mode that mirrors them from
    /// environment variables (see `build_eos_control` in `main.rs`).
    #[cfg(not(feature = "sdk"))]
    pub const ALL: [OptionKey; 5] = [
        OptionKey::UpstreamInterface,
        OptionKey::PrefixHintLength,
        OptionKey::Downstream,
        OptionKey::MaxDrainSeconds,
        OptionKey::RapidCommit,
    ];

    /// The key exactly as it appears in `daemon miapd` running-config.
    pub fn as_str(self) -> &'static str {
        match self {
            OptionKey::UpstreamInterface => "upstream-interface",
            OptionKey::PrefixHintLength => "prefix-hint-length",
            OptionKey::Downstream => "downstream",
            OptionKey::MaxDrainSeconds => "max-drain-seconds",
            OptionKey::RapidCommit => "rapid-commit",
        }
    }
}

impl std::fmt::Display for OptionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Error)]
pub enum DaemonConfigError {
    #[error("missing required agent-option {0}")]
    Missing(OptionKey),
    #[error("invalid {0} agent-option {1:?}: {2}")]
    Invalid(OptionKey, String, String),
    #[error("invalid downstream configuration: {0}")]
    Downstream(#[from] DownstreamConfigError),
    #[error("reading agent-options: {0}")]
    Eos(#[from] EosError),
}

/// Parsed, validated `daemon miapd` configuration (design brief §12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    pub upstream_interface: UpstreamInterface,
    pub prefix_hint_len: PrefixHintLen,
    pub downstreams: Vec<DownstreamConfig>,
    pub max_drain: MaxDrainSeconds,
    pub rapid_commit: bool,
}

impl DaemonConfig {
    /// Load and validate configuration from `daemon <name>` agent-options.
    /// Design brief §12: "Validate all options on load and on change."
    pub async fn load<E: EosControl + ?Sized>(eos: &E) -> Result<Self, DaemonConfigError> {
        let upstream_raw = Self::required(eos, OptionKey::UpstreamInterface).await?;
        let upstream_interface = InterfaceName::new(upstream_raw.clone())
            .map(UpstreamInterface::new)
            .map_err(|e| {
                DaemonConfigError::Invalid(
                    OptionKey::UpstreamInterface,
                    upstream_raw,
                    e.to_string(),
                )
            })?;

        let hint_raw = Self::required(eos, OptionKey::PrefixHintLength).await?;
        let hint: u8 = hint_raw.parse().map_err(|e: std::num::ParseIntError| {
            DaemonConfigError::Invalid(OptionKey::PrefixHintLength, hint_raw.clone(), e.to_string())
        })?;
        let prefix_hint_len = PrefixHintLen::new(hint).map_err(|e| {
            DaemonConfigError::Invalid(OptionKey::PrefixHintLength, hint_raw, e.to_string())
        })?;

        let downstream_raw = Self::required(eos, OptionKey::Downstream).await?;
        let downstreams = DownstreamConfig::parse_list(&downstream_raw)?;

        let max_drain = match eos
            .agent_option(OptionKey::MaxDrainSeconds.as_str())
            .await?
        {
            Some(raw) => {
                let secs: u32 = raw.parse().map_err(|e: std::num::ParseIntError| {
                    DaemonConfigError::Invalid(
                        OptionKey::MaxDrainSeconds,
                        raw.clone(),
                        e.to_string(),
                    )
                })?;
                MaxDrainSeconds::new(secs)
            }
            None => MaxDrainSeconds::default(),
        };

        let rapid_commit = eos
            .agent_option(OptionKey::RapidCommit.as_str())
            .await?
            .map(|raw| raw.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        Ok(Self {
            upstream_interface,
            prefix_hint_len,
            downstreams,
            max_drain,
            rapid_commit,
        })
    }

    async fn required<E: EosControl + ?Sized>(
        eos: &E,
        key: OptionKey,
    ) -> Result<String, DaemonConfigError> {
        eos.agent_option(key.as_str())
            .await?
            .ok_or(DaemonConfigError::Missing(key))
    }

    /// Whether moving from `self` to `other` changes something the
    /// running DHCPv6 client is built on (its bound interface, its
    /// solicit parameters) — those require tearing the client down and
    /// rebuilding it, unlike downstream/drain changes which re-plan in
    /// place.
    pub fn requires_client_restart(&self, other: &Self) -> bool {
        self.upstream_interface != other.upstream_interface
            || self.prefix_hint_len != other.prefix_hint_len
            || self.rapid_commit != other.rapid_commit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miapd_core::eos_control::MockEosControl;

    fn valid_mock() -> MockEosControl {
        let mock = MockEosControl::new();
        mock.set_agent_option("upstream-interface", "Ethernet49");
        mock.set_agent_option("prefix-hint-length", "56");
        mock.set_agent_option("downstream", "Ethernet1:0:1,Ethernet2:1:beef");
        mock
    }

    #[tokio::test]
    async fn loads_valid_config_with_defaults() {
        let mock = valid_mock();
        let config = DaemonConfig::load(&mock).await.unwrap();
        assert_eq!(config.upstream_interface.name().as_str(), "Ethernet49");
        assert_eq!(config.prefix_hint_len.get(), 56);
        assert_eq!(config.downstreams.len(), 2);
        assert_eq!(config.max_drain, MaxDrainSeconds::default());
        assert!(!config.rapid_commit);
    }

    #[tokio::test]
    async fn loads_optional_overrides() {
        let mock = valid_mock();
        mock.set_agent_option("max-drain-seconds", "600");
        mock.set_agent_option("rapid-commit", "true");
        let config = DaemonConfig::load(&mock).await.unwrap();
        assert_eq!(config.max_drain.as_duration(), Duration::from_secs(600));
        assert!(config.rapid_commit);
    }

    #[tokio::test]
    async fn missing_required_option_is_an_error() {
        let mock = MockEosControl::new();
        let err = DaemonConfig::load(&mock).await.unwrap_err();
        assert!(matches!(
            err,
            DaemonConfigError::Missing(OptionKey::UpstreamInterface)
        ));
    }

    #[tokio::test]
    async fn invalid_prefix_hint_length_is_an_error() {
        let mock = valid_mock();
        mock.set_agent_option("prefix-hint-length", "not-a-number");
        let err = DaemonConfig::load(&mock).await.unwrap_err();
        assert!(matches!(
            err,
            DaemonConfigError::Invalid(OptionKey::PrefixHintLength, ..)
        ));
    }

    #[tokio::test]
    async fn invalid_downstream_list_is_an_error() {
        let mock = valid_mock();
        mock.set_agent_option("downstream", "Ethernet1");
        let err = DaemonConfig::load(&mock).await.unwrap_err();
        assert!(matches!(err, DaemonConfigError::Downstream(_)));
    }
}
