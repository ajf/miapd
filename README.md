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

Phase 0/1 done (design brief §17). Core domain logic, the DHCPv6 client, and
the eAPI backend are hardware-free and fully tested. Phase 0 — de-risking the
EOS SDK bridge — ran against a real switch (Arista DCS-7050SX3 family, EOS
4.33.0F, EosSdk 2.23.1) on 2026-07-21: agent registration, `status_set`,
`ip_addr_add`/`ip_addr_del`, and SWIX packaging all confirmed working end to
end. See [`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md)
for what was validated and what changed from the pre-Phase-0 design.

`miapd-eos`'s `SdkBackend` (the real `EosControl` addressing/status
implementation) is now fully implemented and validated on real hardware
too — see `crates/miapd-eos-sys/README.md` for the two real bugs that
porting it surfaced, plus a debugging-lessons note worth reading before
touching that code.

## Layout

```
crates/
  miapd/           binary crate — daemon entrypoint, config, wiring
  miapd-core/      domain types, PrefixPlanner, LeaseStore, EosControl trait
  miapd-dhcp/      DHCPv6 IA_PD client state machine (RFC 8415, dhcproto)
  miapd-eos/       real EosControl impl: SDK backend + eAPI backend
  miapd-eos-sys/   cxx bridge + C++ shim to the EOS SDK (feature-gated)
  phase0-smoke/    Phase 0 validation binary (EOS SDK agent + ip_intf_mgr smoke test)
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

SDK-enabled build, against the real EOS SDK headers/libs (design brief §15).
Phase 0 found the target switch has no C++ toolchain and no internet
egress, so build in an environment whose glibc matches the switch (an
AlmaLinux 9.3 container matched a DCS-7050SX3 on EOS 4.33.0F exactly) rather
than on the switch itself — see
[`crates/miapd-eos-sys/README.md`](crates/miapd-eos-sys/README.md) for the
full recipe:

```
just build-sdk   # requires EOS_SDK_DIR pointing at include/eos + the switch's libeos.so*
```

## License

GPLv3. See [`LICENSE`](LICENSE). The EOS SDK (BSD-3-Clause) and bundled
SQLite (public domain) are permissive dependencies compatible with GPLv3 —
see design brief §14 for the full audit.
