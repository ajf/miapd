# miapd

`miapd` — the IA_PD that's *Missing In Arista*.

A DHCPv6 Prefix Delegation (IA_PD) client daemon for Arista EOS. It solicits
a delegated prefix from an upstream DHCPv6 server, carves it into per-interface
`/64`s for a set of configured downstream interfaces, assigns the switch's own
address on each via the EOS SDK, and drives EOS's native Router Advertisement
(`ipv6 nd prefix`) via eAPI so downstream hosts autoconfigure — including
graceful migration when the upstream delegation changes.

Full design brief: [`docs/design.md`](docs/design.md).

## Status

Early scaffold. See the design brief §17 for the phased implementation plan;
this repo currently targets **Phase 0/1**: hardware-free core domain logic,
with the EOS SDK bridge stubbed behind a feature flag until it can be
validated on real hardware (a 7060SX3 running EOS 4.33.0F) — see
[`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md).

## Layout

```
crates/
  miapd/           binary crate — daemon entrypoint, config, wiring
  miapd-core/      domain types, PrefixPlanner, LeaseStore, EosControl trait
  miapd-dhcp/      DHCPv6 IA_PD client state machine (RFC 8415, dhcproto)
  miapd-eos/       real EosControl impl: SDK backend + eAPI backend
  miapd-eos-sys/   cxx bridge + C++ shim to the EOS SDK (feature-gated)
```

## Building

Requires Rust 1.87+ (the design brief's stated floor is 1.85+; `dhcproto`
0.15 itself needs 1.87, so `rust-toolchain.toml` pins 1.92 — the version
already installed in this environment — to avoid an MSRV mismatch).

Local development (no EOS SDK required — builds `miapd-eos-sys` as a stub):

```
just build
just test
just clippy
```

On-switch build (compile over SSH on the target 7060SX3, against the
installed EOS SDK — see design brief §15):

```
just build-sdk   # requires EOS_SDK_DIR pointing at the on-box SDK headers/libs
```

## License

GPLv3. See [`LICENSE`](LICENSE). The EOS SDK (BSD-3-Clause) and bundled
SQLite (public domain) are permissive dependencies compatible with GPLv3 —
see design brief §14 for the full audit.
