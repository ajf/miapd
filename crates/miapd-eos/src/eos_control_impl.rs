//! Composes [`SdkBackend`] (addressing, agent status/config) and
//! [`EapiBackend`] (`ipv6 nd prefix`) into the single [`EosControl`] trait
//! from `miapd-core` — design brief §5's "`EosControl` is a trait... The
//! real implementation talks to the SDK ... and eAPI."

use crate::eapi::EapiTransport;
use crate::eapi_backend::EapiBackend;
use crate::sdk_backend::SdkBackend;
use async_trait::async_trait;
use miapd_core::eos_control::{AgentOptionChange, EosControl};
use miapd_core::error::EosError;
use miapd_core::types::{
    DownstreamInterface, DownstreamPrefix, PreferredLifetime, PrefixLen, ValidLifetime,
};
use miapd_eos_sys::AgentEvent;
use std::net::Ipv6Addr;

pub struct EosControlImpl<T: EapiTransport> {
    sdk: SdkBackend,
    eapi: EapiBackend<T>,
}

impl<T: EapiTransport> EosControlImpl<T> {
    pub fn new(sdk: SdkBackend, eapi_transport: T) -> Self {
        Self {
            sdk,
            eapi: EapiBackend::new(eapi_transport),
        }
    }
}

#[async_trait]
impl<T: EapiTransport> EosControl for EosControlImpl<T> {
    // Address writes go through eAPI (CLI-source config), not the SDK:
    // SDK-written addresses silently lose source arbitration on any
    // interface that already carries CLI IPv6 config — observed live on
    // a production SVI (see `AddressCli`). Reads stay on the SDK, which
    // reports operational state regardless of source.
    async fn add_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        self.eapi.add_address(interface, address, prefix_len).await
    }

    async fn remove_address(
        &self,
        interface: &DownstreamInterface,
        address: Ipv6Addr,
        prefix_len: PrefixLen,
    ) -> Result<(), EosError> {
        self.eapi
            .remove_address(interface, address, prefix_len)
            .await
    }

    async fn current_addresses(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(Ipv6Addr, PrefixLen)>, EosError> {
        self.sdk.current_addresses(interface).await
    }

    async fn set_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
        valid: ValidLifetime,
        preferred: PreferredLifetime,
    ) -> Result<(), EosError> {
        self.eapi
            .set_nd_prefix(interface, prefix, valid, preferred)
            .await
    }

    async fn remove_nd_prefix(
        &self,
        interface: &DownstreamInterface,
        prefix: DownstreamPrefix,
    ) -> Result<(), EosError> {
        self.eapi.remove_nd_prefix(interface, prefix).await
    }

    async fn current_nd_prefixes(
        &self,
        interface: &DownstreamInterface,
    ) -> Result<Vec<(DownstreamPrefix, ValidLifetime, PreferredLifetime)>, EosError> {
        self.eapi.current_nd_prefixes(interface).await
    }

    async fn status_set(&self, key: &str, value: &str) -> Result<(), EosError> {
        self.sdk.status_set(key, value).await
    }

    async fn status_del(&self, key: &str) -> Result<(), EosError> {
        self.sdk.status_del(key).await
    }

    async fn agent_option(&self, key: &str) -> Result<Option<String>, EosError> {
        self.sdk.agent_option(key).await
    }

    /// Claims the SDK backend's raw [`AgentEvent`] stream and forwards
    /// just the `OptionChanged` events, mapping EOS's empty-string
    /// "unset" convention to `None` (same as [`Self::agent_option`]).
    fn take_option_changes(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<AgentOptionChange>> {
        let mut events = self.sdk.take_events()?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let AgentEvent::OptionChanged { name, value } = event {
                    let _ = tx.send(AgentOptionChange {
                        key: name,
                        value: (!value.is_empty()).then_some(value),
                    });
                }
            }
        });
        Some(rx)
    }
}
