//! Real `EosControl` implementation: SDK backend (interface address
//! reads, agent status/config) + eAPI backend (`ipv6 address` and
//! `ipv6 nd prefix` writes, reconciliation reads). See `docs/design.md`.
//!
//! The `eapi` module and `EapiBackend` need no EOS SDK and are fully
//! tested here. `sdk_backend` and `eos_control_impl` need the real EOS
//! SDK (via `miapd-eos-sys`'s `sdk` feature) and are gated accordingly —
//! see `sdk_backend`'s module doc for what was validated on real
//! hardware.

pub mod eapi;
pub mod eapi_backend;
#[cfg(feature = "sdk")]
pub mod eos_control_impl;
#[cfg(feature = "sdk")]
pub mod sdk_backend;

pub use eapi_backend::EapiBackend;
#[cfg(feature = "sdk")]
pub use eos_control_impl::EosControlImpl;
#[cfg(feature = "sdk")]
pub use sdk_backend::SdkBackend;
