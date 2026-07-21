//! Real `EosControl` implementation: SDK backend (interface addressing,
//! agent status/config) + eAPI backend (`ipv6 nd prefix`, reconciliation
//! reads). See `docs/design.md` §10 in the repo root.
//!
//! The `eapi` module and `EapiBackend` need no EOS SDK and are fully
//! tested here. `SdkBackend` is an honestly-scoped skeleton pending Phase
//! 0 hardware validation of the SDK's threading model — see its module
//! doc.

pub mod eapi;
pub mod eapi_backend;
pub mod eos_control_impl;
pub mod sdk_backend;

pub use eapi_backend::EapiBackend;
pub use eos_control_impl::EosControlImpl;
pub use sdk_backend::SdkBackend;
