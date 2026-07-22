//! Typed command sets for the `ipv6 nd prefix` surface (design brief §10),
//! plus the text parser for reading it back during reconciliation.

use miapd_core::types::{
    DownstreamInterface, DownstreamPrefix, LifetimeSeconds, PreferredLifetime, PrefixLen,
    ValidLifetime,
};
use serde::Serialize;

/// One EOS CLI command as sent in an eAPI `runCmds` request — its own
/// type so command strings can't be confused with any other string
/// flowing through the eAPI layer. Serializes as a bare JSON string
/// (that's the wire format `runCmds` expects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct EapiCommand(String);

impl EapiCommand {
    pub fn new(command: impl Into<String>) -> Self {
        Self(command.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// EOS's documented `ipv6 nd prefix` defaults (design brief §3), used
/// when a line in `show running-config` doesn't specify lifetimes
/// explicitly (CLI allows `ipv6 nd prefix <prefix>` with no lifetimes).
const DEFAULT_VALID_LIFETIME_SECS: u32 = 2_592_000;
const DEFAULT_PREFERRED_LIFETIME_SECS: u32 = 604_800;

/// Builders and the readback parser for the `ipv6 nd prefix` CLI
/// surface.
pub struct NdPrefixCli;

impl NdPrefixCli {
    /// `enable` + `configure` + `interface <name>` + `ipv6 nd prefix
    /// <prefix> <valid> <preferred>`.
    pub fn set(
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) -> Vec<EapiCommand> {
        vec![
            EapiCommand::new("enable"),
            EapiCommand::new("configure"),
            EapiCommand::new(format!("interface {}", interface.name())),
            EapiCommand::new(format!(
                "ipv6 nd prefix {} {} {}",
                prefix.net(),
                valid.0.as_raw(),
                preferred.0.as_raw()
            )),
        ]
    }

    /// `enable` + `configure` + `interface <name>` + `no ipv6 nd prefix
    /// <prefix>`.
    pub fn remove(interface: &DownstreamInterface, prefix: DownstreamPrefix) -> Vec<EapiCommand> {
        vec![
            EapiCommand::new("enable"),
            EapiCommand::new("configure"),
            EapiCommand::new(format!("interface {}", interface.name())),
            EapiCommand::new(format!("no ipv6 nd prefix {}", prefix.net())),
        ]
    }

    /// The single command to read back `interface`'s current `ipv6 nd
    /// prefix` state — parse with [`Self::parse`].
    pub fn show(interface: &DownstreamInterface) -> EapiCommand {
        EapiCommand::new(format!(
            "show running-config section interface {}",
            interface.name()
        ))
    }

    /// Parse `ipv6 nd prefix <prefix> [<valid> [<preferred>]] [flags...]`
    /// lines out of a `show running-config section interface <name>` text
    /// blob. Missing lifetimes fall back to EOS's documented defaults.
    pub fn parse(config_text: &str) -> Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)> {
        config_text
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("ipv6 nd prefix ")?;
                let mut tokens = rest.split_whitespace();

                let net: ipnet::Ipv6Net = tokens.next()?.parse().ok()?;
                let prefix = DownstreamPrefix::new(net).ok()?;

                let valid = tokens
                    .next()
                    .and_then(|t| t.parse::<u32>().ok())
                    .unwrap_or(DEFAULT_VALID_LIFETIME_SECS);
                let preferred = tokens
                    .next()
                    .and_then(|t| t.parse::<u32>().ok())
                    .unwrap_or(DEFAULT_PREFERRED_LIFETIME_SECS);

                Some((
                    prefix,
                    ValidLifetime(LifetimeSeconds::from_raw(valid)),
                    PreferredLifetime(LifetimeSeconds::from_raw(preferred)),
                ))
            })
            .collect()
    }
}

/// Builders for the `ipv6 address` CLI surface. Interface addresses are
/// written as CLI-source config (via eAPI) rather than through the SDK's
/// `ip_intf_mgr`: on real hardware, an SDK-written address silently
/// loses source arbitration on any interface that already carries CLI
/// IPv6 config (even just `ipv6 enable`) — observed live on a
/// production SVI. CLI-source writes coexist deterministically with the
/// rest of the interface's config.
pub struct AddressCli;

impl AddressCli {
    /// `enable` + `configure` + `interface <name>` + `ipv6 address
    /// <addr>/<len>`.
    pub fn set(
        interface: &DownstreamInterface,
        address: std::net::Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Vec<EapiCommand> {
        vec![
            EapiCommand::new("enable"),
            EapiCommand::new("configure"),
            EapiCommand::new(format!("interface {}", interface.name())),
            EapiCommand::new(format!("ipv6 address {}/{}", address, prefix_len.get())),
        ]
    }

    /// `enable` + `configure` + `interface <name>` + `no ipv6 address
    /// <addr>/<len>`.
    pub fn remove(
        interface: &DownstreamInterface,
        address: std::net::Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Vec<EapiCommand> {
        vec![
            EapiCommand::new("enable"),
            EapiCommand::new("configure"),
            EapiCommand::new(format!("interface {}", interface.name())),
            EapiCommand::new(format!("no ipv6 address {}/{}", address, prefix_len.get())),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miapd_core::types::InterfaceName;

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    fn as_strs(cmds: &[EapiCommand]) -> Vec<&str> {
        cmds.iter().map(EapiCommand::as_str).collect()
    }

    #[test]
    fn set_has_expected_shape() {
        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let cmds = NdPrefixCli::set(
            &iface("Ethernet1"),
            prefix,
            ValidLifetime(LifetimeSeconds::Finite(3600)),
            PreferredLifetime(LifetimeSeconds::Finite(1800)),
        );
        assert_eq!(
            as_strs(&cmds),
            vec![
                "enable",
                "configure",
                "interface Ethernet1",
                "ipv6 nd prefix 2001:db8:abcd::/64 3600 1800",
            ]
        );
    }

    #[test]
    fn remove_has_expected_shape() {
        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let cmds = NdPrefixCli::remove(&iface("Ethernet1"), prefix);
        assert_eq!(
            as_strs(&cmds),
            vec![
                "enable",
                "configure",
                "interface Ethernet1",
                "no ipv6 nd prefix 2001:db8:abcd::/64",
            ]
        );
    }

    #[test]
    fn parse_reads_explicit_lifetimes() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64 3600 1800\n   ipv6 address 2001:db8:abcd::1/64\n";
        let parsed = NdPrefixCli::parse(text);
        assert_eq!(parsed.len(), 1);
        let (prefix, valid, preferred) = &parsed[0];
        assert_eq!(prefix.net(), "2001:db8:abcd::/64".parse().unwrap());
        assert_eq!(valid.0, LifetimeSeconds::Finite(3600));
        assert_eq!(preferred.0, LifetimeSeconds::Finite(1800));
    }

    #[test]
    fn parse_falls_back_to_eos_defaults() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64\n";
        let parsed = NdPrefixCli::parse(text);
        assert_eq!(
            parsed[0].1.0,
            LifetimeSeconds::Finite(DEFAULT_VALID_LIFETIME_SECS)
        );
        assert_eq!(
            parsed[0].2.0,
            LifetimeSeconds::Finite(DEFAULT_PREFERRED_LIFETIME_SECS)
        );
    }

    #[test]
    fn parse_ignores_unrelated_lines() {
        let text = "interface Ethernet1\n   ipv6 address 2001:db8:abcd::1/64\n   no autostate\n";
        assert!(NdPrefixCli::parse(text).is_empty());
    }

    #[test]
    fn parse_handles_multiple_interfaces_worth_of_lines() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64 3600 1800\ninterface Ethernet2\n   ipv6 nd prefix 2001:db8:abcd:1::/64 7200 3600\n";
        assert_eq!(NdPrefixCli::parse(text).len(), 2);
    }
}
