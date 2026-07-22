//! The seam between domain logic and the switch (design brief §5, §10).
//! Nothing above this trait knows whether it's talking to real EOS SDK/eAPI
//! or a mock — that's what makes the daemon testable without hardware.

use crate::error::EosError;
use crate::types::{
    DownstreamInterface, DownstreamPrefix, PreferredLifetime, PrefixLen, ValidLifetime,
};
use async_trait::async_trait;
use std::net::Ipv6Addr;
use tokio::sync::mpsc;

#[async_trait]
pub trait EosControl: Send + Sync {
    /// Set the SDK address merge mode for `interface`. `false` — the
    /// EOS default, and what miapd pins — is replace-style arbitration
    /// by source priority: miapd owns IPv6 addressing on its downstream
    /// interfaces, and static CLI addresses there are unsupported
    /// (they'd win arbitration and displace the delegated address).
    /// `true` (merge with other sources) proved untrustworthy on real
    /// hardware: the agent's addresses silently stopped applying, and
    /// the state stuck across restarts.
    async fn set_address_merge_mode(
        &self,
        interface: &DownstreamInterface,
        merge: bool,
    ) -> Result<(), EosError>;

    /// Idempotently ensure `address/prefix_len` is assigned on `interface`.
    async fn add_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError>;

    /// Idempotently ensure `address/prefix_len` is absent from `interface`.
    async fn remove_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError>;

    /// Read the addresses currently configured on `interface` (SDK
    /// `ip_intf_mgr.ip_addrs`).
    async fn current_addresses(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(Ipv6Addr, PrefixLen)>, EosError>;

    /// Set (or update) an `ipv6 nd prefix <prefix> <valid> <preferred>`
    /// entry on `interface` via eAPI.
    async fn set_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) -> Result<(), EosError>;

    /// Remove an `ipv6 nd prefix` entry via eAPI.
    async fn remove_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
    ) -> Result<(), EosError>;

    /// Read the `ipv6 nd prefix` entries currently configured on
    /// `interface` via eAPI `show running-config`.
    async fn current_nd_prefixes(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>, EosError>;

    /// Publish a `show daemon <name>` status field via the SDK agent's
    /// `status_set`.
    async fn status_set(&self, key: &str, value: &str) -> Result<(), EosError>;

    /// Delete a previously published status field. Published values
    /// otherwise persist in Sysdb — even across daemon deregistration
    /// (confirmed on hardware) — so stale keys must be removed
    /// explicitly.
    async fn status_del(&self, key: &str) -> Result<(), EosError>;

    /// Read a `daemon` agent-option by name.
    async fn agent_option(&self, key: &str) -> Result<Option<String>, EosError>;

    /// Claim the stream of agent-option change notifications (EOS fires
    /// `on_agent_option` per changed option). Returns `None` if already
    /// claimed — the stream has exactly one consumer, the daemon's run
    /// loop, which reloads and re-plans on each change (design brief
    /// §12: "Validate all options on load and on change").
    fn take_option_changes(&self) -> Option<mpsc::UnboundedReceiver<AgentOptionChange>>;
}

/// One `daemon` agent-option change as reported by EOS. `value` is
/// `None` when the option was unset (EOS reports that as an empty
/// string; the backend maps it, matching [`EosControl::agent_option`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOptionChange {
    pub key: String,
    pub value: Option<String>,
}

/// One operation recorded by [`MockEosControl`], for asserting the exact
/// sequence the daemon issues (design brief §16: "assert the daemon issues
/// the expected SDK/eAPI operations in the expected order").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EosOp {
    SetAddressMergeMode {
        interface: DownstreamInterface,
        merge: bool,
    },
    AddAddress {
        interface: DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    },
    RemoveAddress {
        interface: DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    },
    SetNdPrefix {
        interface: DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    },
    RemoveNdPrefix {
        interface: DownstreamInterface,
        prefix: DownstreamPrefix,
    },
    StatusSet {
        key: String,
        value: String,
    },
    StatusDel {
        key: String,
    },
}

type AddressTable = std::collections::HashMap<DownstreamInterface, Vec<(Ipv6Addr, PrefixLen)>>;
type NdPrefixTable = std::collections::HashMap<
    DownstreamInterface,
    Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>,
>;

/// Hardware-free `EosControl`: records every call in order and serves
/// canned address/nd-prefix state, configurable per test.
pub struct MockEosControl {
    ops: std::sync::Mutex<Vec<EosOp>>,
    addresses: std::sync::Mutex<AddressTable>,
    nd_prefixes: std::sync::Mutex<NdPrefixTable>,
    agent_options: std::sync::Mutex<std::collections::HashMap<String, String>>,
    option_change_tx: mpsc::UnboundedSender<AgentOptionChange>,
    option_change_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<AgentOptionChange>>>,
}

impl Default for MockEosControl {
    fn default() -> Self {
        let (option_change_tx, option_change_rx) = mpsc::unbounded_channel();
        Self {
            ops: std::sync::Mutex::default(),
            addresses: std::sync::Mutex::default(),
            nd_prefixes: std::sync::Mutex::default(),
            agent_options: std::sync::Mutex::default(),
            option_change_tx,
            option_change_rx: std::sync::Mutex::new(Some(option_change_rx)),
        }
    }
}

impl MockEosControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ops(&self) -> Vec<EosOp> {
        self.ops.lock().expect("mock mutex poisoned").clone()
    }

    pub fn seed_address(
        &self,
        interface: DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) {
        self.addresses
            .lock()
            .expect("mock mutex poisoned")
            .entry(interface)
            .or_default()
            .push((address, prefix_len));
    }

    pub fn seed_nd_prefix(
        &self,
        interface: DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) {
        self.nd_prefixes
            .lock()
            .expect("mock mutex poisoned")
            .entry(interface)
            .or_default()
            .push((prefix, valid, preferred));
    }

    pub fn set_agent_option(&self, key: impl Into<String>, value: impl Into<String>) {
        self.agent_options
            .lock()
            .expect("mock mutex poisoned")
            .insert(key.into(), value.into());
    }

    /// Change an option *at runtime*: update the stored value and emit an
    /// [`AgentOptionChange`], mirroring EOS firing `on_agent_option` when
    /// an operator edits `daemon` config. An empty value models `no
    /// option <key>` (EOS reports unset as empty — see `agent_option`).
    pub fn change_agent_option(&self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        self.set_agent_option(key.clone(), value.clone());
        let _ = self.option_change_tx.send(AgentOptionChange {
            key,
            value: (!value.is_empty()).then_some(value),
        });
    }
}

#[async_trait]
impl EosControl for MockEosControl {
    async fn set_address_merge_mode(
        &self,
        interface: &DownstreamInterface,
        merge: bool,
    ) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::SetAddressMergeMode {
                interface: interface.clone(),
                merge,
            });
        Ok(())
    }

    async fn add_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::AddAddress {
                interface: interface.clone(),
                address,
                prefix_len,
            });
        let mut addrs = self.addresses.lock().expect("mock mutex poisoned");
        let entry = addrs.entry(interface.clone()).or_default();
        if !entry.iter().any(|(a, l)| *a == address && *l == prefix_len) {
            entry.push((address, prefix_len));
        }
        Ok(())
    }

    async fn remove_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::RemoveAddress {
                interface: interface.clone(),
                address,
                prefix_len,
            });
        if let Some(entry) = self
            .addresses
            .lock()
            .expect("mock mutex poisoned")
            .get_mut(interface)
        {
            entry.retain(|(a, l)| !(*a == address && *l == prefix_len));
        }
        Ok(())
    }

    async fn current_addresses(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(Ipv6Addr, PrefixLen)>, EosError> {
        Ok(self
            .addresses
            .lock()
            .expect("mock mutex poisoned")
            .get(interface)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::SetNdPrefix {
                interface: interface.clone(),
                prefix,
                valid,
                preferred,
            });
        let mut nd = self.nd_prefixes.lock().expect("mock mutex poisoned");
        let entry = nd.entry(interface.clone()).or_default();
        entry.retain(|(p, _, _)| *p != prefix);
        entry.push((prefix, valid, preferred));
        Ok(())
    }

    async fn remove_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
    ) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::RemoveNdPrefix {
                interface: interface.clone(),
                prefix,
            });
        if let Some(entry) = self
            .nd_prefixes
            .lock()
            .expect("mock mutex poisoned")
            .get_mut(interface)
        {
            entry.retain(|(p, _, _)| *p != prefix);
        }
        Ok(())
    }

    async fn current_nd_prefixes(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>, EosError> {
        Ok(self
            .nd_prefixes
            .lock()
            .expect("mock mutex poisoned")
            .get(interface)
            .cloned()
            .unwrap_or_default())
    }

    async fn status_set(&self, key: &str, value: &str) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::StatusSet {
                key: key.to_string(),
                value: value.to_string(),
            });
        Ok(())
    }

    async fn status_del(&self, key: &str) -> Result<(), EosError> {
        self.ops
            .lock()
            .expect("mock mutex poisoned")
            .push(EosOp::StatusDel {
                key: key.to_string(),
            });
        Ok(())
    }

    async fn agent_option(&self, key: &str) -> Result<Option<String>, EosError> {
        // Match the real backend's hardware-confirmed behavior: EOS
        // reports an unset option as an empty string, which the SDK
        // backend maps to `None` — an empty seeded value must therefore
        // read back as `None` here too.
        Ok(self
            .agent_options
            .lock()
            .expect("mock mutex poisoned")
            .get(key)
            .filter(|value| !value.is_empty())
            .cloned())
    }

    fn take_option_changes(&self) -> Option<mpsc::UnboundedReceiver<AgentOptionChange>> {
        self.option_change_rx
            .lock()
            .expect("mock mutex poisoned")
            .take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{InterfaceName, LifetimeSeconds};

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    #[tokio::test]
    async fn records_ops_in_order() {
        let mock = MockEosControl::new();
        let interface = iface("Ethernet1");
        let prefix = DownstreamPrefix::new("2001:db8::/64".parse().unwrap()).unwrap();

        mock.add_address(
            &interface,
            "2001:db8::1".parse().unwrap(),
            PrefixLen::new(64).unwrap(),
        )
        .await
        .unwrap();
        mock.set_nd_prefix(
            &interface,
            prefix,
            ValidLifetime(LifetimeSeconds::Finite(3600)),
            PreferredLifetime(LifetimeSeconds::Finite(1800)),
        )
        .await
        .unwrap();

        assert_eq!(mock.ops().len(), 2);
        assert!(matches!(mock.ops()[0], EosOp::AddAddress { .. }));
        assert!(matches!(mock.ops()[1], EosOp::SetNdPrefix { .. }));
    }

    #[tokio::test]
    async fn seeded_state_is_readable() {
        let mock = MockEosControl::new();
        let interface = iface("Ethernet1");
        mock.seed_address(
            interface.clone(),
            "2001:db8::1".parse().unwrap(),
            PrefixLen::new(64).unwrap(),
        );

        let addrs = mock.current_addresses(&interface).await.unwrap();
        assert_eq!(addrs.len(), 1);
    }
}
