//! Typed command sets for the `ipv6 nd prefix` surface (design brief §10),
//! plus the text parser for reading it back during reconciliation.

use miapd_core::types::{
    DownstreamInterface, DownstreamPrefix, LifetimeSeconds, PreferredLifetime, ValidLifetime,
};

/// EOS's documented `ipv6 nd prefix` defaults (design brief §3), used
/// when a line in `show running-config` doesn't specify lifetimes
/// explicitly (CLI allows `ipv6 nd prefix <prefix>` with no lifetimes).
const DEFAULT_VALID_LIFETIME_SECS: u32 = 2_592_000;
const DEFAULT_PREFERRED_LIFETIME_SECS: u32 = 604_800;

/// `enable` + `configure` + `interface <name>` + `ipv6 nd prefix <prefix>
/// <valid> <preferred>`.
pub fn set_nd_prefix_cmds(
    interface: &DownstreamInterface,
    prefix: DownstreamPrefix,
    valid: ValidLifetime,
    preferred: PreferredLifetime,
) -> Vec<String> {
    vec![
        "enable".to_string(),
        "configure".to_string(),
        format!("interface {}", interface.name()),
        format!(
            "ipv6 nd prefix {} {} {}",
            prefix.net(),
            valid.0.as_raw(),
            preferred.0.as_raw()
        ),
    ]
}

/// `enable` + `configure` + `interface <name>` + `no ipv6 nd prefix <prefix>`.
pub fn remove_nd_prefix_cmds(
    interface: &DownstreamInterface,
    prefix: DownstreamPrefix,
) -> Vec<String> {
    vec![
        "enable".to_string(),
        "configure".to_string(),
        format!("interface {}", interface.name()),
        format!("no ipv6 nd prefix {}", prefix.net()),
    ]
}

/// The single command to read back `interface`'s current `ipv6 nd
/// prefix` state — parse with [`parse_nd_prefixes`].
pub fn show_interface_config_cmd(interface: &DownstreamInterface) -> String {
    format!("show running-config section interface {}", interface.name())
}

/// Parse `ipv6 nd prefix <prefix> [<valid> [<preferred>]] [flags...]`
/// lines out of a `show running-config section interface <name>` text
/// blob. Missing lifetimes fall back to EOS's documented defaults.
pub fn parse_nd_prefixes(
    config_text: &str,
) -> Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use miapd_core::types::InterfaceName;

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    #[test]
    fn set_nd_prefix_cmds_has_expected_shape() {
        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let cmds = set_nd_prefix_cmds(
            &iface("Ethernet1"),
            prefix,
            ValidLifetime(LifetimeSeconds::Finite(3600)),
            PreferredLifetime(LifetimeSeconds::Finite(1800)),
        );
        assert_eq!(
            cmds,
            vec![
                "enable".to_string(),
                "configure".to_string(),
                "interface Ethernet1".to_string(),
                "ipv6 nd prefix 2001:db8:abcd::/64 3600 1800".to_string(),
            ]
        );
    }

    #[test]
    fn remove_nd_prefix_cmds_has_expected_shape() {
        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let cmds = remove_nd_prefix_cmds(&iface("Ethernet1"), prefix);
        assert_eq!(
            cmds,
            vec![
                "enable".to_string(),
                "configure".to_string(),
                "interface Ethernet1".to_string(),
                "no ipv6 nd prefix 2001:db8:abcd::/64".to_string(),
            ]
        );
    }

    #[test]
    fn parse_nd_prefixes_reads_explicit_lifetimes() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64 3600 1800\n   ipv6 address 2001:db8:abcd::1/64\n";
        let parsed = parse_nd_prefixes(text);
        assert_eq!(parsed.len(), 1);
        let (prefix, valid, preferred) = &parsed[0];
        assert_eq!(prefix.net(), "2001:db8:abcd::/64".parse().unwrap());
        assert_eq!(valid.0, LifetimeSeconds::Finite(3600));
        assert_eq!(preferred.0, LifetimeSeconds::Finite(1800));
    }

    #[test]
    fn parse_nd_prefixes_falls_back_to_eos_defaults() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64\n";
        let parsed = parse_nd_prefixes(text);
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
    fn parse_nd_prefixes_ignores_unrelated_lines() {
        let text = "interface Ethernet1\n   ipv6 address 2001:db8:abcd::1/64\n   no autostate\n";
        assert!(parse_nd_prefixes(text).is_empty());
    }

    #[test]
    fn parse_nd_prefixes_handles_multiple_interfaces_worth_of_lines() {
        let text = "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64 3600 1800\ninterface Ethernet2\n   ipv6 nd prefix 2001:db8:abcd:1::/64 7200 3600\n";
        let parsed = parse_nd_prefixes(text);
        assert_eq!(parsed.len(), 2);
    }
}
