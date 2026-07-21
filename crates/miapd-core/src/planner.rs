//! Turns a delegated prefix + downstream configuration into the desired
//! per-interface state, and diffs that against what's actually configured
//! on the switch (design brief §7, §9).

use crate::config::DownstreamConfig;
use crate::error::PlanError;
use crate::types::{
    DelegatedPrefix, DownstreamInterface, DownstreamPrefix, PreferredLifetime, PrefixLen,
    ValidLifetime,
};
use std::net::Ipv6Addr;

/// The desired state for one downstream interface under the current
/// delegation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownstreamPlan {
    pub interface: DownstreamInterface,
    pub prefix: DownstreamPrefix,
    pub switch_address: Ipv6Addr,
    pub valid_lifetime: ValidLifetime,
    pub preferred_lifetime: PreferredLifetime,
}

/// What's actually configured on one downstream interface, as read back
/// from `EosControl` for reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActualInterfaceState {
    pub interface: DownstreamInterface,
    pub addresses: Vec<(Ipv6Addr, PrefixLen)>,
    pub nd_prefixes: Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>,
}

/// The reconciliation diff between desired and actual state: what to
/// program, and what stale state to tear down.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReconcileDiff {
    /// Interfaces missing their desired address/nd-prefix entirely, or
    /// whose lifetimes are out of date: (re)apply these.
    pub to_apply: Vec<DownstreamPlan>,
    /// (interface, prefix, address) entries present on a configured
    /// interface but not in the desired set for the current delegation —
    /// stale entries from a prior run or delegation. `None` for the
    /// address means only the nd-prefix entry needs removing (no address
    /// on the interface fell inside that stale /64).
    pub to_remove: Vec<(DownstreamInterface, DownstreamPrefix, Option<Ipv6Addr>)>,
}

pub struct PrefixPlanner;

impl PrefixPlanner {
    /// Compute the desired state for every configured downstream interface
    /// under `delegated`, given the lifetimes carried by the current
    /// IA_PD lease.
    pub fn plan(
        delegated: &DelegatedPrefix,
        downstreams: &[DownstreamConfig],
        valid_lifetime: ValidLifetime,
        preferred_lifetime: PreferredLifetime,
    ) -> Result<Vec<DownstreamPlan>, PlanError> {
        downstreams
            .iter()
            .map(|cfg| {
                let prefix = delegated
                    .downstream_prefix(cfg.prefix_offset)
                    .map_err(|source| PlanError {
                        interface: cfg.interface.clone(),
                        source,
                    })?;
                let switch_address = prefix.host_address(cfg.host_offset);
                Ok(DownstreamPlan {
                    interface: cfg.interface.clone(),
                    prefix,
                    switch_address,
                    valid_lifetime,
                    preferred_lifetime,
                })
            })
            .collect()
    }

    /// Diff `desired` against `actual`, per interface. Anything on a
    /// configured interface that isn't in `desired` for the current
    /// delegation is flagged for removal (startup reconciliation, §9).
    /// Lifetime-only drift is treated as needing re-application (idempotent
    /// on the EOS side).
    ///
    /// Staleness is keyed off `ipv6 nd prefix` entries, since that's the
    /// state that actually drives RA and must never advertise a withdrawn
    /// delegation. A stale entry's paired address (if any address on the
    /// interface falls inside that /64) is removed alongside it.
    pub fn reconcile(desired: &[DownstreamPlan], actual: &[ActualInterfaceState]) -> ReconcileDiff {
        let mut diff = ReconcileDiff::default();

        for plan in desired {
            let matches = actual.iter().any(|a| {
                a.interface == plan.interface
                    && a.addresses
                        .iter()
                        .any(|(addr, _)| *addr == plan.switch_address)
                    && a.nd_prefixes.iter().any(|(p, valid, preferred)| {
                        *p == plan.prefix
                            && *valid == plan.valid_lifetime
                            && *preferred == plan.preferred_lifetime
                    })
            });
            if !matches {
                diff.to_apply.push(plan.clone());
            }
        }

        for actual_iface in actual {
            for (prefix, _, _) in &actual_iface.nd_prefixes {
                let is_desired = desired
                    .iter()
                    .any(|p| p.interface == actual_iface.interface && p.prefix == *prefix);
                if is_desired {
                    continue;
                }
                let address = actual_iface
                    .addresses
                    .iter()
                    .find(|(addr, _)| prefix.net().contains(addr))
                    .map(|(addr, _)| *addr);
                diff.to_remove
                    .push((actual_iface.interface.clone(), *prefix, address));
            }
        }

        diff
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HostOffset, InterfaceName, LifetimeSeconds, PrefixOffset};

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    fn valid(secs: u32) -> ValidLifetime {
        ValidLifetime(LifetimeSeconds::Finite(secs))
    }

    fn preferred(secs: u32) -> PreferredLifetime {
        PreferredLifetime(LifetimeSeconds::Finite(secs))
    }

    #[test]
    fn plan_computes_exact_slash64_and_address() {
        let delegated = DelegatedPrefix::new("2001:db8:abcd::/56".parse().unwrap());
        let downstreams = vec![
            DownstreamConfig {
                interface: iface("Ethernet1"),
                prefix_offset: PrefixOffset::new(0),
                host_offset: HostOffset::new(1),
            },
            DownstreamConfig {
                interface: iface("Ethernet2"),
                prefix_offset: PrefixOffset::new(1),
                host_offset: HostOffset::new(0xbeef),
            },
        ];

        let plans =
            PrefixPlanner::plan(&delegated, &downstreams, valid(3600), preferred(1800)).unwrap();

        assert_eq!(plans[0].prefix.net(), "2001:db8:abcd::/64".parse().unwrap());
        assert_eq!(
            plans[0].switch_address,
            "2001:db8:abcd::1".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(
            plans[1].prefix.net(),
            "2001:db8:abcd:1::/64".parse().unwrap()
        );
        assert_eq!(
            plans[1].switch_address,
            "2001:db8:abcd:1::beef".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn plan_rejects_overflowing_offset_with_interface_context() {
        let delegated = DelegatedPrefix::new("2001:db8:abcd::/60".parse().unwrap());
        let downstreams = vec![DownstreamConfig {
            interface: iface("Ethernet1"),
            prefix_offset: PrefixOffset::new(99),
            host_offset: HostOffset::DEFAULT,
        }];

        let err = PrefixPlanner::plan(&delegated, &downstreams, valid(3600), preferred(1800))
            .unwrap_err();
        assert_eq!(err.interface, iface("Ethernet1"));
    }

    #[test]
    fn reconcile_flags_missing_interface_for_apply() {
        let plan = DownstreamPlan {
            interface: iface("Ethernet1"),
            prefix: DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap(),
            switch_address: "2001:db8:abcd::1".parse().unwrap(),
            valid_lifetime: valid(3600),
            preferred_lifetime: preferred(1800),
        };
        let diff = PrefixPlanner::reconcile(std::slice::from_ref(&plan), &[]);
        assert_eq!(diff.to_apply, vec![plan]);
        assert!(diff.to_remove.is_empty());
    }

    #[test]
    fn reconcile_flags_stale_prefix_for_removal() {
        let stale_prefix = DownstreamPrefix::new("2001:db8:abcd:9::/64".parse().unwrap()).unwrap();
        let stale_addr: Ipv6Addr = "2001:db8:abcd:9::1".parse().unwrap();
        let actual = ActualInterfaceState {
            interface: iface("Ethernet1"),
            addresses: vec![(stale_addr, PrefixLen::new(64).unwrap())],
            nd_prefixes: vec![(stale_prefix, valid(3600), preferred(1800))],
        };

        let diff = PrefixPlanner::reconcile(&[], &[actual]);
        assert_eq!(
            diff.to_remove,
            vec![(iface("Ethernet1"), stale_prefix, Some(stale_addr))]
        );
    }

    #[test]
    fn reconcile_flags_stale_prefix_without_address_for_removal() {
        // A stale nd-prefix with no address inside its /64 still needs
        // withdrawing — with nothing to remove address-wise.
        let stale_prefix = DownstreamPrefix::new("2001:db8:abcd:9::/64".parse().unwrap()).unwrap();
        let actual = ActualInterfaceState {
            interface: iface("Ethernet1"),
            addresses: vec![],
            nd_prefixes: vec![(stale_prefix, valid(3600), preferred(1800))],
        };

        let diff = PrefixPlanner::reconcile(&[], &[actual]);
        assert_eq!(
            diff.to_remove,
            vec![(iface("Ethernet1"), stale_prefix, None)]
        );
    }

    #[test]
    fn reconcile_leaves_matching_state_alone() {
        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        let addr: Ipv6Addr = "2001:db8:abcd::1".parse().unwrap();
        let plan = DownstreamPlan {
            interface: iface("Ethernet1"),
            prefix,
            switch_address: addr,
            valid_lifetime: valid(3600),
            preferred_lifetime: preferred(1800),
        };
        let actual = ActualInterfaceState {
            interface: iface("Ethernet1"),
            addresses: vec![(addr, PrefixLen::new(64).unwrap())],
            nd_prefixes: vec![(prefix, valid(3600), preferred(1800))],
        };

        let diff = PrefixPlanner::reconcile(std::slice::from_ref(&plan), &[actual]);
        assert!(diff.to_apply.is_empty());
        assert!(diff.to_remove.is_empty());
    }
}
