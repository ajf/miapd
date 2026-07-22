//! The eAPI half of `EosControl`: `ipv6 address` + `ipv6 nd prefix`
//! config writes and reconciliation reads. Composed with the SDK
//! status/read backend (see `sdk_backend`) into the full trait in
//! `eos_control_impl`.

use crate::eapi::{AddressCli, EapiClient, EapiFormat, EapiTransport, NdPrefixCli};
use miapd_core::error::EosError;
use miapd_core::types::{
    DownstreamInterface, DownstreamPrefix, PreferredLifetime, PrefixLen, ValidLifetime,
};
use std::net::Ipv6Addr;

pub struct EapiBackend<T: EapiTransport> {
    client: EapiClient<T>,
}

impl<T: EapiTransport> EapiBackend<T> {
    pub fn new(transport: T) -> Self {
        Self {
            client: EapiClient::new(transport),
        }
    }

    /// Install the switch's own address as CLI-source config — see
    /// [`AddressCli`] for why this doesn't go through the SDK.
    pub async fn add_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        let cmds = AddressCli::set(interface, address, prefix_len);
        self.client.run_cmds(&cmds, EapiFormat::Json).await?;
        Ok(())
    }

    pub async fn remove_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        let cmds = AddressCli::remove(interface, address, prefix_len);
        self.client.run_cmds(&cmds, EapiFormat::Json).await?;
        Ok(())
    }

    pub async fn set_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) -> Result<(), EosError> {
        let cmds = NdPrefixCli::set(interface, prefix, valid, preferred);
        self.client.run_cmds(&cmds, EapiFormat::Json).await?;
        Ok(())
    }

    pub async fn remove_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
    ) -> Result<(), EosError> {
        let cmds = NdPrefixCli::remove(interface, prefix);
        self.client.run_cmds(&cmds, EapiFormat::Json).await?;
        Ok(())
    }

    pub async fn current_nd_prefixes(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>, EosError> {
        let cmd = NdPrefixCli::show(interface);
        let outputs = self.client.run_cmds_text(&[cmd]).await?;
        let text = outputs
            .first()
            .ok_or_else(|| EosError::Eapi("show running-config returned no output".to_string()))?;
        Ok(NdPrefixCli::parse(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eapi::MockEapiTransport;
    use miapd_core::types::{InterfaceName, LifetimeSeconds};

    fn iface(name: &str) -> DownstreamInterface {
        DownstreamInterface::new(InterfaceName::new(name).unwrap())
    }

    #[tokio::test]
    async fn set_nd_prefix_issues_expected_commands() {
        let mock = MockEapiTransport::new();
        mock.push_response(serde_json::json!({ "result": [{}, {}, {}, {}] }).to_string());
        let backend = EapiBackend::new(mock);

        let prefix = DownstreamPrefix::new("2001:db8:abcd::/64".parse().unwrap()).unwrap();
        backend
            .set_nd_prefix(
                &iface("Ethernet1"),
                prefix,
                ValidLifetime(LifetimeSeconds::Finite(3600)),
                PreferredLifetime(LifetimeSeconds::Finite(1800)),
            )
            .await
            .unwrap();

        let requests = backend.client.transport().requests();
        let sent: serde_json::Value = serde_json::from_slice(&requests[0]).unwrap();
        assert_eq!(
            sent["params"]["cmds"],
            serde_json::json!([
                "enable",
                "configure",
                "interface Ethernet1",
                "ipv6 nd prefix 2001:db8:abcd::/64 3600 1800"
            ])
        );
    }

    #[tokio::test]
    async fn current_nd_prefixes_parses_text_output() {
        let mock = MockEapiTransport::new();
        mock.push_response(
            serde_json::json!({
                "result": [
                    { "output": "interface Ethernet1\n   ipv6 nd prefix 2001:db8:abcd::/64 3600 1800\n" }
                ]
            })
            .to_string(),
        );
        let backend = EapiBackend::new(mock);
        let prefixes = backend
            .current_nd_prefixes(&iface("Ethernet1"))
            .await
            .unwrap();
        assert_eq!(prefixes.len(), 1);
        assert_eq!(prefixes[0].0.net(), "2001:db8:abcd::/64".parse().unwrap());
    }
}
