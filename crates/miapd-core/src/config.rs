//! Per-interface downstream configuration, as decoded from the
//! `downstream` EOS daemon agent-option (design brief §12).

use crate::types::{DownstreamInterface, HostOffset, InterfaceName, PrefixOffset};

/// One entry of the `downstream` option: `interface:prefix-offset[:host-offset]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownstreamConfig {
    pub interface: DownstreamInterface,
    pub prefix_offset: PrefixOffset,
    pub host_offset: HostOffset,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("downstream entry {0:?} is missing the interface:prefix-offset fields")]
    MalformedEntry(String),
    #[error("downstream entry {0:?} has a non-numeric prefix offset: {1:?}")]
    InvalidPrefixOffset(String, String),
    #[error("downstream entry {0:?} has a non-hex host offset: {1:?}")]
    InvalidHostOffset(String, String),
    #[error("interface name invalid in downstream entry {0:?}: {1}")]
    InvalidInterface(String, #[source] crate::error::TypeError),
    #[error("duplicate downstream interface {0}")]
    DuplicateInterface(DownstreamInterface),
    #[error("duplicate downstream prefix offset {0}")]
    DuplicatePrefixOffset(PrefixOffset),
}

impl DownstreamConfig {
    /// Parse a single `interface:prefix-offset[:host-offset]` entry.
    /// `prefix-offset` is decimal; `host-offset` (if present) is hex, per
    /// the example in the design brief (`Ethernet2:1:beef`).
    pub fn parse(entry: &str) -> Result<Self, ConfigError> {
        let mut parts = entry.splitn(3, ':');
        let (Some(iface_raw), Some(offset_raw)) = (parts.next(), parts.next()) else {
            return Err(ConfigError::MalformedEntry(entry.to_string()));
        };
        let host_raw = parts.next();

        let interface = InterfaceName::new(iface_raw)
            .map(DownstreamInterface::new)
            .map_err(|e| ConfigError::InvalidInterface(entry.to_string(), e))?;

        let prefix_offset = offset_raw.parse::<u64>().map_err(|_| {
            ConfigError::InvalidPrefixOffset(entry.to_string(), offset_raw.to_string())
        })?;

        let host_offset = match host_raw {
            Some(h) => u64::from_str_radix(h, 16)
                .map_err(|_| ConfigError::InvalidHostOffset(entry.to_string(), h.to_string()))?,
            None => HostOffset::DEFAULT.get(),
        };

        Ok(Self {
            interface,
            prefix_offset: PrefixOffset::new(prefix_offset),
            host_offset: HostOffset::new(host_offset),
        })
    }

    /// Parse the full comma-separated `downstream` option value, rejecting
    /// duplicate interfaces and duplicate prefix offsets — two interfaces
    /// carving the same /64 is an address overlap EOS rejects (confirmed
    /// on hardware: `eos::address_overlap_error`).
    pub fn parse_list(value: &str) -> Result<Vec<Self>, ConfigError> {
        let mut seen_interfaces = std::collections::HashSet::new();
        let mut seen_offsets = std::collections::HashSet::new();
        let entries = value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Self::parse)
            .collect::<Result<Vec<_>, _>>()?;
        for entry in &entries {
            if !seen_interfaces.insert(entry.interface.clone()) {
                return Err(ConfigError::DuplicateInterface(entry.interface.clone()));
            }
            if !seen_offsets.insert(entry.prefix_offset) {
                return Err(ConfigError::DuplicatePrefixOffset(entry.prefix_offset));
            }
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entry_with_host_offset() {
        let cfg = DownstreamConfig::parse("Ethernet2:1:beef").unwrap();
        assert_eq!(cfg.interface.name().as_str(), "Ethernet2");
        assert_eq!(cfg.prefix_offset.get(), 1);
        assert_eq!(cfg.host_offset.get(), 0xbeef);
    }

    #[test]
    fn parses_entry_defaulting_host_offset() {
        let cfg = DownstreamConfig::parse("Ethernet1:0").unwrap();
        assert_eq!(cfg.host_offset.get(), 1);
    }

    #[test]
    fn parses_comma_separated_list() {
        let cfgs = DownstreamConfig::parse_list("Ethernet1:0:1,Ethernet2:1:beef").unwrap();
        assert_eq!(cfgs.len(), 2);
        assert_eq!(cfgs[1].host_offset.get(), 0xbeef);
    }

    #[test]
    fn rejects_duplicate_interfaces() {
        let err = DownstreamConfig::parse_list("Ethernet1:0,Ethernet1:1").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicateInterface(_)));
    }

    #[test]
    fn rejects_duplicate_prefix_offsets() {
        let err = DownstreamConfig::parse_list("Ethernet1:0,Ethernet2:0").unwrap_err();
        assert!(matches!(err, ConfigError::DuplicatePrefixOffset(_)));
    }

    #[test]
    fn rejects_malformed_entry() {
        let err = DownstreamConfig::parse("Ethernet1").unwrap_err();
        assert!(matches!(err, ConfigError::MalformedEntry(_)));
    }

    #[test]
    fn rejects_non_hex_host_offset() {
        let err = DownstreamConfig::parse("Ethernet1:0:zzzz").unwrap_err();
        assert!(matches!(err, ConfigError::InvalidHostOffset(_, _)));
    }
}
